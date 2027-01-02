// index.rs — SQLite index: index / diff / query / --db variants of du, big, recent, find
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;

use crate::du::{rollup, Pair};
use crate::fsops::{
    abspath_str, basename_str, dirname_str, join_name, list_dir_entries, DirEnt, Glob,
};
use crate::util::{
    emit_rows, file_row, fmt_of, human, jnum_f, jnum_i, jnum_u, now_f, now_tstr, obj, parse_since,
    py_fstr, py_json, render_file_rows, round2, tstr, vs_owned, Args, CmdResult, Ctx, VERSION_PY,
};

const SCHEMA_ENTRIES: &str =
    "CREATE TABLE entries(path TEXT PRIMARY KEY, kind INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL) WITHOUT ROWID";
const SCHEMA_META: &str = "CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT)";

fn header_is_wal(p: &Path) -> bool {
    let mut h = [0u8; 100];
    match fs::File::open(p).and_then(|mut f| f.read_exact(&mut h)) {
        Ok(()) => h[18] == 2 && h[19] == 2,
        Err(_) => false,
    }
}

fn sqlite_uri_immutable(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file:");
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out.push_str("?immutable=1");
    out
}

fn open_ro(path: &str) -> Result<Connection, String> {
    let ap = abspath_str(path);
    let ap_path = Path::new(&ap);
    if !ap_path.exists() {
        return Err(format!("ff: index not found: {}", ap));
    }
    if ap_path.is_dir() {
        return Err(format!("ff: index is a directory: {}", ap));
    }
    let mut flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let open_path: String;
    let wal_mode = header_is_wal(ap_path);
    let wal_path = format!("{}-wal", ap);
    let shm_path = format!("{}-shm", ap);
    if wal_mode && !Path::new(&wal_path).exists() {
        // A clean/checkpointed WAL database has no -wal/-shm sidecars. Opening it
        // normally with SQLite would create them even in read-only mode; immutable
        // mode reads the main database without touching the directory.
        open_path = sqlite_uri_immutable(ap_path);
        flags |= OpenFlags::SQLITE_OPEN_URI;
    } else if wal_mode && Path::new(&wal_path).exists() && !Path::new(&shm_path).exists() {
        return Err(format!(
            "ff: refusing to open WAL database read-only without creating its -shm sidecar: {} (close the writer or checkpoint first)",
            ap
        ));
    } else {
        open_path = ap.clone();
    }
    let conn = Connection::open_with_flags(&open_path, flags).map_err(|e| format!("ff: {}", e))?;
    let _ = conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true);
    conn.set_limit(
        rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH,
        MAX_QUERY_VALUE_BYTES as i32,
    )
    .map_err(|e| format!("ff: {}", e))?;
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_COLUMN, 256)
        .map_err(|e| format!("ff: {}", e))?;
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_EXPR_DEPTH, 100)
        .map_err(|e| format!("ff: {}", e))?;
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_COMPOUND_SELECT, 50)
        .map_err(|e| format!("ff: {}", e))?;
    conn.execute_batch("PRAGMA query_only=ON")
        .map_err(|e| format!("ff: {}", e))?;
    Ok(conn)
}

fn is_ff_index_file(path: &str) -> bool {
    let Ok(conn) = open_ro(path) else {
        return false;
    };
    let has_tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('entries','meta')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_tables < 2 {
        return false;
    }
    conn.prepare("SELECT k, v FROM meta LIMIT 1").is_ok()
        && conn
            .prepare("SELECT path, kind, size, mtime FROM entries LIMIT 1")
            .is_ok()
}

fn db_meta(conn: &Connection) -> HashMap<String, String> {
    let mut m = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT k, v FROM meta") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(k), Ok(v)) = (r.get::<_, String>(0), r.get::<_, Option<String>>(1)) {
                    m.insert(k, v.unwrap_or_default());
                }
            }
        }
    }
    m
}

fn isqrt(x: u64) -> usize {
    let mut r = (x as f64).sqrt() as usize;
    while (r + 1) * (r + 1) <= x as usize {
        r += 1;
    }
    while r * r > x as usize {
        r -= 1;
    }
    r
}

struct BuildCleanup {
    tmp: String,
}
impl Drop for BuildCleanup {
    fn drop(&mut self) {
        for suf in ["", "-journal", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{}", self.tmp, suf));
        }
    }
}

/// The previous snapshot and the live SQLite build share one directory.
struct IndexOutput {
    dir: PathBuf,
    db: String,
    tmp: String,
}

impl IndexOutput {
    fn in_tree(root: &str, db: &str, tmp: &str, db_exists: bool) -> Option<Self> {
        let root = Path::new(root);
        let mut dir = Path::new(db).parent()?.to_owned();
        // A root-level output already uses the walk's spelling. Otherwise
        // resolve aliases once and skip filtering for an external destination.
        if dir != root {
            if let (Ok(base), Ok(dest)) = (root.canonicalize(), dir.canonicalize()) {
                dir = root.join(dest.strip_prefix(base).ok()?);
            }
        }
        let mut name = basename_str(db);
        // A symlink is already skipped by the walker. Its target is still input.
        if cfg!(windows) && db_exists && !Path::new(db).is_symlink() {
            if let Ok(path) = fs::canonicalize(db) {
                name = basename_str(&path.to_string_lossy());
            }
        }
        Some(Self {
            dir,
            db: name,
            tmp: basename_str(tmp),
        })
    }
}

fn list_index_dir(d: &str, output: Option<&IndexOutput>) -> Option<Vec<DirEnt>> {
    let mut entries = list_dir_entries(d)?;
    if let Some(out) = output.filter(|out| out.dir == Path::new(d)) {
        entries.retain(|e| e.kind != 'f' || (e.name != out.db && e.name != out.tmp));
    }
    Some(entries)
}

struct IdxDir {
    rows: Vec<(String, i64, i64, i64)>,
    subs: Vec<String>,
    errs: i64,
    // Directory exceeded INDEX_DIR_ROW_CAP entries: its buffer was dropped and
    // the caller re-walks it on the streaming serial path.
    too_big: bool,
}

/// Directories with at least this many entries are indexed by the streaming
/// serial path instead of buffering all rows of the directory in memory.
const INDEX_DIR_ROW_CAP: usize = 50_000;

fn index_emit_rows(
    rows: Vec<(String, i64, i64, i64)>,
    ins: &mut rusqlite::Statement<'_>,
    conn: &Connection,
    batch: &mut Vec<(String, i64, i64, i64)>,
    files: &mut i64,
    dirs: &mut i64,
    total: &mut u64,
) -> Result<(), String> {
    for (p, kk, s, m) in rows {
        if kk == 1 {
            *dirs += 1;
        } else {
            *files += 1;
            *total += s as u64;
        }
        batch.push((p, kk, s, m));
        if batch.len() >= 5000 {
            // `entries` is a WITHOUT ROWID table keyed by path: inserting each
            // batch in path order turns scattered B-tree page inserts into a
            // mostly ascending sweep.
            batch.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            for (p, kk, s, m) in batch.drain(..) {
                ins.execute(params![p, kk, s, m])
                    .map_err(|e| format!("ff index: {}", e))?;
            }
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("ff index: {}", e))?;
            conn.execute_batch("BEGIN")
                .map_err(|e| format!("ff index: {}", e))?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn index_walk_big_dir(
    d: &str,
    output: Option<&IndexOutput>,
    excl_g: &[Glob],
    stack: &mut Vec<String>,
    ins: &mut rusqlite::Statement<'_>,
    conn: &Connection,
    batch: &mut Vec<(String, i64, i64, i64)>,
    files: &mut i64,
    dirs: &mut i64,
    total: &mut u64,
    errors: &mut i64,
) -> Result<(), String> {
    let entries = match list_index_dir(d, output) {
        Some(e) => e,
        None => {
            *errors += 1;
            return Ok(());
        }
    };
    let mut chunk: Vec<(String, i64, i64, i64)> = Vec::with_capacity(4096);
    for (ent_idx, ent) in entries.iter().enumerate() {
        if ent_idx % 1024 == 0 && crate::mcp::cancel_requested() {
            return Err("ff index: cancelled".to_string());
        }
        match ent.kind {
            'd' if !ent.reparse_dir => {
                if excl_g.iter().any(|g| g.is_match(&ent.name)) {
                    continue;
                }
                let path = join_name(d, &ent.name);
                chunk.push((path.clone(), 1, 0, ent.mtime_ns / 1_000_000_000));
                stack.push(path);
            }
            'f' => {
                let path = join_name(d, &ent.name);
                chunk.push((path, 0, ent.size as i64, ent.mtime_ns / 1_000_000_000));
            }
            _ => continue,
        }
        if chunk.len() >= 4096 {
            index_emit_rows(
                std::mem::take(&mut chunk),
                ins,
                conn,
                batch,
                files,
                dirs,
                total,
            )?;
        }
    }
    if !chunk.is_empty() {
        index_emit_rows(chunk, ins, conn, batch, files, dirs, total)?;
    }
    Ok(())
}

pub fn cmd_index(a: &Args, cx: &mut Ctx) -> CmdResult {
    let root = abspath_str(&a.str("path"));
    let db_raw = a.str("db");
    if db_raw.trim().is_empty() {
        return Err("ff index: --db must not be empty".to_string());
    }
    let db = abspath_str(&db_raw);
    let db_path = Path::new(&db);
    if db_path.is_dir() {
        return Err(format!("ff index: --db is a directory: {}", db));
    }
    let db_exists = db_path.exists();
    if db_exists && !is_ff_index_file(&db) {
        return Err(format!(
            "ff index: refusing to overwrite existing non-index file: {}",
            db
        ));
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = format!("{}.{}.{}.building", db, std::process::id(), nonce);
    let _cleanup = BuildCleanup { tmp: tmp.clone() };
    let conn = Connection::open(&tmp).map_err(|e| format!("ff index: {}", e))?;
    conn.execute_batch(
        "PRAGMA page_size=8192; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; \
         PRAGMA temp_store=MEMORY; PRAGMA cache_size=-131072; PRAGMA locking_mode=EXCLUSIVE;",
    )
    .map_err(|e| format!("ff index: {}", e))?;
    conn.execute_batch(&format!("{}; {}", SCHEMA_ENTRIES, SCHEMA_META))
        .map_err(|e| format!("ff index: {}", e))?;

    let excl = a.list("exclude");
    let excl_g: Vec<Glob> = excl.iter().map(|p| Glob::new(p, cfg!(windows))).collect();
    let output = IndexOutput::in_tree(&root, &db, &tmp, db_exists);

    let t0 = std::time::Instant::now();
    let mut errors: i64 = 0;
    let mut files: i64 = 0;
    let mut dirs: i64 = 0;
    let mut total: u64 = 0;
    let mut batch: Vec<(String, i64, i64, i64)> = Vec::new();
    let mut stack: Vec<String> = vec![root.clone()];
    let mut ins = conn
        .prepare("INSERT INTO entries VALUES (?,?,?,?)")
        .map_err(|e| format!("ff index: {}", e))?;
    conn.execute_batch("BEGIN")
        .map_err(|e| format!("ff index: {}", e))?;
    let threads = crate::fsops::par_threads();
    const DIR_BATCH: usize = 256;
    const DIR_PAR_MIN: usize = 32;
    // Per-directory scan → None when read_dir fails (one error), else the rows
    // to insert and the subdirectories to descend into.  The SQLite writes stay
    // on this thread; only the filesystem walk is parallel.
    let scan = |d: &String| -> Option<IdxDir> {
        let entries = list_index_dir(d, output.as_ref())?;
        let mut out = IdxDir {
            rows: Vec::new(),
            subs: Vec::new(),
            errs: 0,
            too_big: false,
        };
        for (ent_idx, ent) in entries.iter().enumerate() {
            if ent_idx % 1024 == 0 && crate::mcp::cancel_requested() {
                break;
            }
            if out.rows.len() >= INDEX_DIR_ROW_CAP {
                out.too_big = true;
                out.rows.clear();
                out.subs.clear();
                out.errs = 0;
                break;
            }
            match ent.kind {
                'd' if !ent.reparse_dir => {
                    if excl_g.iter().any(|g| g.is_match(&ent.name)) {
                        continue;
                    }
                    let path = join_name(d, &ent.name);
                    out.rows
                        .push((path.clone(), 1, 0, ent.mtime_ns / 1_000_000_000));
                    out.subs.push(path);
                }
                'f' => {
                    let path = join_name(d, &ent.name);
                    out.rows
                        .push((path, 0, ent.size as i64, ent.mtime_ns / 1_000_000_000));
                }
                _ => continue,
            }
        }
        Some(out)
    };
    let res = std::thread::scope(|scope| -> Result<bool, String> {
        let mut pool: Option<crate::fsops::Pool<'_, String, Option<IdxDir>>> = None;
        let mut batch_dirs: Vec<String> = Vec::with_capacity(DIR_BATCH);
        let mut big_dirs: Vec<String> = Vec::new();
        while !stack.is_empty() {
            if crate::mcp::cancel_requested() {
                return Ok(true);
            }
            batch_dirs.clear();
            while batch_dirs.len() < DIR_BATCH {
                match stack.pop() {
                    Some(d) => batch_dirs.push(d),
                    None => break,
                }
            }
            let cur = std::mem::take(&mut batch_dirs);
            let results: Vec<Option<IdxDir>> = if threads > 1 && cur.len() >= DIR_PAR_MIN {
                let p = pool.get_or_insert_with(|| crate::fsops::Pool::new(scope, threads, &scan));
                p.map(cur.clone())
            } else {
                cur.iter().map(&scan).collect()
            };
            big_dirs.clear();
            for (di, res) in results.into_iter().enumerate() {
                let out = match res {
                    Some(o) => o,
                    None => {
                        errors += 1;
                        continue;
                    }
                };
                errors += out.errs;
                if out.too_big {
                    big_dirs.push(cur[di].clone());
                    continue;
                }
                for d in out.subs {
                    stack.push(d);
                }
                index_emit_rows(
                    out.rows, &mut ins, &conn, &mut batch, &mut files, &mut dirs, &mut total,
                )?;
            }
            for d in &big_dirs {
                index_walk_big_dir(
                    d,
                    output.as_ref(),
                    &excl_g,
                    &mut stack,
                    &mut ins,
                    &conn,
                    &mut batch,
                    &mut files,
                    &mut dirs,
                    &mut total,
                    &mut errors,
                )?;
            }
            if crate::mcp::cancel_requested() {
                return Ok(true);
            }
        }
        Ok(false)
    });
    if res? {
        return Err("ff index: cancelled".to_string());
    }
    batch.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (p, kk, s, m) in batch.drain(..) {
        ins.execute(params![p, kk, s, m])
            .map_err(|e| format!("ff index: {}", e))?;
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let meta = vec![
        ("root", root.clone()),
        ("version", VERSION_PY.to_string()),
        ("finished", now_tstr()),
        ("elapsed_s", format!("{:.2}", elapsed)),
        ("files", files.to_string()),
        ("dirs", dirs.to_string()),
        ("bytes", total.to_string()),
        ("errors", errors.to_string()),
        ("excludes", excl.join(";")),
    ];
    {
        let mut mi = conn
            .prepare("INSERT OR REPLACE INTO meta VALUES (?,?)")
            .map_err(|e| format!("ff index: {}", e))?;
        for (k, v) in &meta {
            mi.execute(params![k, v])
                .map_err(|e| format!("ff index: {}", e))?;
        }
    }
    conn.execute_batch("COMMIT")
        .map_err(|e| format!("ff index: {}", e))?;
    drop(ins);
    conn.close().map_err(|(_, e)| format!("ff index: {}", e))?;
    fs::rename(&tmp, &db).map_err(|e| format!("ff index: {}", e))?;

    let doc = obj(vec![
        ("path", vs_owned(root.clone())),
        ("db", vs_owned(db.clone())),
        ("files", jnum_i(files)),
        ("dirs", jnum_i(dirs)),
        ("bytes", jnum_u(total)),
        ("errors", jnum_i(errors)),
        ("elapsed_s", jnum_f(round2(elapsed))),
    ]);
    match fmt_of(a) {
        "json" => {
            let _ = writeln!(cx.out, "{}", py_json(&doc));
        }
        "jsonl" => {
            let _ = writeln!(cx.out, "{}", py_json(&doc));
        }
        "tsv" => {
            let _ = writeln!(cx.out, "path\tdb\tfiles\tdirs\tbytes\terrors\telapsed_s");
            let _ = writeln!(
                cx.out,
                "{}\t{}\t{}\t{}\t{}\t{}\t{:.2}",
                root, db, files, dirs, total, errors, elapsed
            );
        }
        _ => {
            let _ = writeln!(
                cx.out,
                "indexed\t{}\t{}\t{}\t{:.2}s\t{}",
                files, dirs, total, elapsed, db
            );
        }
    }
    Ok(0)
}

// --------------------------------------------------------------------------- //
// diff
// --------------------------------------------------------------------------- //
#[derive(PartialEq, Eq)]
struct DiffItem {
    abs_delta: u64,
    path: String,
    row: Value,
}
impl Ord for DiffItem {
    fn cmp(&self, o: &Self) -> Ordering {
        self.abs_delta
            .cmp(&o.abs_delta)
            .then(self.path.cmp(&o.path))
    }
}
impl PartialOrd for DiffItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

struct Ent {
    path: String,
    kind: i64,
    size: i64,
    mtime: i64,
}

fn next_ent(rows: &mut rusqlite::Rows) -> Option<Ent> {
    match rows.next() {
        Ok(Some(r)) => Some(Ent {
            path: r.get::<_, String>(0).unwrap_or_default(),
            kind: r.get::<_, i64>(1).unwrap_or(0),
            size: r.get::<_, i64>(2).unwrap_or(0),
            mtime: r.get::<_, i64>(3).unwrap_or(0),
        }),
        _ => None,
    }
}

pub fn cmd_diff(a: &Args, cx: &mut Ctx) -> CmdResult {
    let c1 = open_ro(&a.str("old"))?;
    let c2 = open_ro(&a.str("new"))?;
    let top = a.int_nz("top", 50).max(0) as usize;
    let mut s1 = c1
        .prepare("SELECT path, kind, size, mtime FROM entries ORDER BY path")
        .map_err(|e| format!("ff: {}", e))?;
    let mut s2 = c2
        .prepare("SELECT path, kind, size, mtime FROM entries ORDER BY path")
        .map_err(|e| format!("ff: {}", e))?;
    let mut r1 = s1.query([]).map_err(|e| format!("ff: {}", e))?;
    let mut r2 = s2.query([]).map_err(|e| format!("ff: {}", e))?;
    let mut e1 = next_ent(&mut r1);
    let mut e2 = next_ent(&mut r2);

    let mut heap: BinaryHeap<Reverse<DiffItem>> = BinaryHeap::new();
    let mut cnt: HashMap<&'static str, (i64, i64)> = HashMap::new();
    for k in ["added", "removed", "grown", "shrunk", "touched"] {
        cnt.insert(k, (0, 0));
    }
    let push = |heap: &mut BinaryHeap<Reverse<DiffItem>>, delta: i64, row: Value| {
        let ad = delta.unsigned_abs();
        let path = row
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if heap.len() < top {
            heap.push(Reverse(DiffItem {
                abs_delta: ad,
                path,
                row,
            }));
        } else if let Some(Reverse(min_i)) = heap.peek() {
            if ad > min_i.abs_delta {
                heap.pop();
                heap.push(Reverse(DiffItem {
                    abs_delta: ad,
                    path,
                    row,
                }));
            }
        }
    };

    let mut diff_ix = 0usize;
    loop {
        if e1.is_none() && e2.is_none() {
            break;
        }
        diff_ix += 1;
        if diff_ix.is_multiple_of(4096) && crate::mcp::cancel_requested() {
            return Ok(1);
        }
        let take1 = match (&e1, &e2) {
            (Some(x), Some(y)) => x.path < y.path,
            (Some(_), None) => true,
            _ => false,
        };
        if take1 {
            let x = e1.take().unwrap();
            cnt.get_mut("removed").unwrap().0 += 1;
            cnt.get_mut("removed").unwrap().1 += x.size;
            push(
                &mut heap,
                -x.size,
                obj(vec![
                    ("change", vs_owned("removed".to_string())),
                    ("path", vs_owned(x.path.clone())),
                    ("old_size", jnum_i(x.size)),
                    ("new_size", jnum_i(0)),
                    ("delta", jnum_i(-x.size)),
                    ("old_time", vs_owned(tstr(x.mtime))),
                    ("new_time", vs_owned(String::new())),
                ]),
            );
            e1 = next_ent(&mut r1);
            continue;
        }
        let take2 = match (&e1, &e2) {
            (_, Some(y)) => match &e1 {
                Some(x) => y.path < x.path,
                None => true,
            },
            _ => false,
        };
        if take2 {
            let y = e2.take().unwrap();
            cnt.get_mut("added").unwrap().0 += 1;
            cnt.get_mut("added").unwrap().1 += y.size;
            push(
                &mut heap,
                y.size,
                obj(vec![
                    ("change", vs_owned("added".to_string())),
                    ("path", vs_owned(y.path.clone())),
                    ("old_size", jnum_i(0)),
                    ("new_size", jnum_i(y.size)),
                    ("delta", jnum_i(y.size)),
                    ("old_time", vs_owned(String::new())),
                    ("new_time", vs_owned(tstr(y.mtime))),
                ]),
            );
            e2 = next_ent(&mut r2);
            continue;
        }
        // same path
        let x = e1.take().unwrap();
        let y = e2.take().unwrap();
        if x.kind != y.kind {
            cnt.get_mut("removed").unwrap().0 += 1;
            cnt.get_mut("removed").unwrap().1 += x.size;
            cnt.get_mut("added").unwrap().0 += 1;
            cnt.get_mut("added").unwrap().1 += y.size;
            push(
                &mut heap,
                std::cmp::max(x.size, y.size),
                obj(vec![
                    ("change", vs_owned("replaced".to_string())),
                    ("path", vs_owned(x.path.clone())),
                    ("old_size", jnum_i(x.size)),
                    ("new_size", jnum_i(y.size)),
                    ("delta", jnum_i(y.size - x.size)),
                    ("old_time", vs_owned(tstr(x.mtime))),
                    ("new_time", vs_owned(tstr(y.mtime))),
                ]),
            );
        } else if x.size != y.size {
            let d = y.size - x.size;
            let name = if d > 0 {
                cnt.get_mut("grown").unwrap().0 += 1;
                cnt.get_mut("grown").unwrap().1 += d;
                "grew"
            } else {
                cnt.get_mut("shrunk").unwrap().0 += 1;
                cnt.get_mut("shrunk").unwrap().1 += -d;
                "shrank"
            };
            push(
                &mut heap,
                d,
                obj(vec![
                    ("change", vs_owned(name.to_string())),
                    ("path", vs_owned(x.path.clone())),
                    ("old_size", jnum_i(x.size)),
                    ("new_size", jnum_i(y.size)),
                    ("delta", jnum_i(d)),
                    ("old_time", vs_owned(tstr(x.mtime))),
                    ("new_time", vs_owned(tstr(y.mtime))),
                ]),
            );
        } else if x.mtime != y.mtime {
            cnt.get_mut("touched").unwrap().0 += 1;
        }
        e1 = next_ent(&mut r1);
        e2 = next_ent(&mut r2);
    }

    let mut items: Vec<DiffItem> = heap.into_iter().map(|Reverse(it)| it).collect();
    items.sort_by(|x, y| y.abs_delta.cmp(&x.abs_delta).then(x.path.cmp(&y.path)));
    let rows: Vec<Value> = items.into_iter().map(|it| it.row).collect();

    let net = cnt["added"].1 + cnt["grown"].1 - cnt["removed"].1 - cnt["shrunk"].1;
    let summary = obj(vec![
        ("old", vs_owned(a.str("old"))),
        ("new", vs_owned(a.str("new"))),
        (
            "added",
            obj(vec![
                ("files", jnum_i(cnt["added"].0)),
                ("bytes", jnum_i(cnt["added"].1)),
            ]),
        ),
        (
            "removed",
            obj(vec![
                ("files", jnum_i(cnt["removed"].0)),
                ("bytes", jnum_i(cnt["removed"].1)),
            ]),
        ),
        (
            "grown",
            obj(vec![
                ("files", jnum_i(cnt["grown"].0)),
                ("bytes", jnum_i(cnt["grown"].1)),
            ]),
        ),
        (
            "shrunk",
            obj(vec![
                ("files", jnum_i(cnt["shrunk"].0)),
                ("bytes", jnum_i(cnt["shrunk"].1)),
            ]),
        ),
        ("touched", obj(vec![("files", jnum_i(cnt["touched"].0))])),
        ("net_bytes", jnum_i(net)),
    ]);

    emit_rows(
        cx.out,
        a,
        &rows,
        Some(&summary),
        &["change", "delta", "old_size", "new_size", "path"],
        &mut |w, rows, s| {
            let s = s.unwrap();
            let g = |p: &str, k: &str| {
                s.get(p)
                    .and_then(|v| v.get(k))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
            };
            let signed = |x: i64| format!("{:+}", x);
            let _ = writeln!(
                w,
                "net\t{}",
                signed(s.get("net_bytes").and_then(|v| v.as_i64()).unwrap_or(0))
            );
            let _ = writeln!(w, "added\t{}\t{}", g("added", "files"), g("added", "bytes"));
            let _ = writeln!(
                w,
                "removed\t{}\t{}",
                g("removed", "files"),
                g("removed", "bytes")
            );
            let _ = writeln!(w, "grown\t{}\t{}", g("grown", "files"), g("grown", "bytes"));
            let _ = writeln!(
                w,
                "shrunk\t{}\t{}",
                g("shrunk", "files"),
                g("shrunk", "bytes")
            );
            let _ = writeln!(w, "touched\t{}", g("touched", "files"));
            for r in rows {
                let _ = writeln!(
                    w,
                    "{}\t{}\t{}\t{}\t{}",
                    r.get("change").and_then(|v| v.as_str()).unwrap_or(""),
                    signed(r.get("delta").and_then(|v| v.as_i64()).unwrap_or(0)),
                    r.get("old_size").map(|v| v.to_string()).unwrap_or_default(),
                    r.get("new_size").map(|v| v.to_string()).unwrap_or_default(),
                    r.get("path").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
        },
    );
    Ok(0)
}

// --------------------------------------------------------------------------- //
// query
// --------------------------------------------------------------------------- //
fn sql_json(v: rusqlite::types::ValueRef) -> Value {
    use rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => jnum_i(i),
        ValueRef::Real(f) => jnum_f(f),
        ValueRef::Text(t) => vs_owned(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => vs_owned(String::from_utf8_lossy(b).into_owned()),
    }
}

fn sql_text(v: rusqlite::types::ValueRef) -> String {
    use rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => py_fstr(f),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn sql_err_msg(e: &rusqlite::Error) -> String {
    // rusqlite appends " in <sql> at offset <n>"; Python sqlite3 shows only the message
    let s = e.to_string();
    if let Some(pos) = s.rfind(" at offset ") {
        let head = &s[..pos];
        if let Some(p2) = head.rfind(" in ") {
            return head[..p2].to_string();
        }
    }
    s
}

const MAX_QUERY_ROWS: i64 = 100_000;
const MAX_QUERY_VALUE_BYTES: usize = 1024 * 1024;
const MAX_QUERY_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const QUERY_DEFAULT_TIMEOUT: f64 = 30.0;

fn query_interrupted(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(err, _) if err.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

fn query_err(e: &rusqlite::Error) -> String {
    if query_interrupted(e) {
        "ff query: query timed out or was cancelled".to_string()
    } else if matches!(
        e,
        rusqlite::Error::SqliteFailure(err, _) if err.code == rusqlite::ErrorCode::TooBig
    ) {
        format!(
            "ff query: result value exceeds {} bytes",
            MAX_QUERY_VALUE_BYTES
        )
    } else {
        format!("ff query: {}", sql_err_msg(e))
    }
}

pub fn cmd_query(a: &Args, cx: &mut Ctx) -> CmdResult {
    let mut conn = open_ro(&a.str("db"))?;
    let timeout = a.float_or("timeout", QUERY_DEFAULT_TIMEOUT);
    if !timeout.is_finite() || timeout <= 0.0 || timeout > 86400.0 {
        return Err(format!(
            "ff query: --timeout must be a finite number of seconds in (0, 86400] (got {})",
            timeout
        ));
    }
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    conn.progress_handler(
        1000,
        Some(move || crate::mcp::cancel_requested() || Instant::now() >= deadline),
    )
    .map_err(|e| format!("ff query: {}", e))?;
    let sql = a.str("sql");
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) => return Err(query_err(&e)),
    };
    // query_only + READ_ONLY stop writes, but ATTACH / VACUUM INTO still create files.
    // Reject anything SQLite itself does not consider a read-only statement.
    if !stmt.readonly() {
        return Err("ff query: only read-only statements are allowed".to_string());
    }
    let cols: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let raw_limit = a.opt_i("limit").unwrap_or(1000);
    if !(0..=MAX_QUERY_ROWS).contains(&raw_limit) {
        return Err(format!(
            "ff query: --limit must be between 0 and {} (got {})",
            MAX_QUERY_ROWS, raw_limit
        ));
    }
    let limit = if raw_limit == 0 {
        MAX_QUERY_ROWS
    } else {
        raw_limit
    };
    let mut rows: Vec<Value> = Vec::new();
    let mut truncated = false;
    let mut total_value_bytes: usize = 0;
    {
        let mut rs = match stmt.query([]) {
            Ok(r) => r,
            Err(e) => return Err(query_err(&e)),
        };
        loop {
            if crate::mcp::cancel_requested() || Instant::now() >= deadline {
                return Err("ff query: query timed out or was cancelled".to_string());
            }
            match rs.next() {
                Ok(Some(r)) => {
                    if rows.len() as i64 >= limit {
                        truncated = true;
                        break;
                    }
                    const CELL_OVERHEAD_BYTES: usize = 32;
                    let mut pairs: Vec<(&str, Value)> = Vec::new();
                    for (ci, c) in cols.iter().enumerate() {
                        let vr = r.get_ref(ci).map_err(|e| query_err(&e))?;
                        let vlen = match &vr {
                            ValueRef::Text(t) | ValueRef::Blob(t) => t.len(),
                            _ => 0,
                        };
                        if vlen > MAX_QUERY_VALUE_BYTES {
                            return Err(format!(
                                "ff query: result value exceeds {} bytes in column '{}'",
                                MAX_QUERY_VALUE_BYTES, c
                            ));
                        }
                        let cell_cost = CELL_OVERHEAD_BYTES
                            .saturating_add(c.len())
                            .saturating_add(vlen);
                        total_value_bytes = total_value_bytes.saturating_add(cell_cost);
                        if total_value_bytes > MAX_QUERY_TOTAL_BYTES {
                            return Err(format!(
                                "ff query: result set exceeds {} bytes of values; reduce columns/rows",
                                MAX_QUERY_TOTAL_BYTES
                            ));
                        }
                        pairs.push((c.as_str(), sql_json(vr)));
                    }
                    rows.push(obj(pairs));
                }
                Ok(None) => break,
                Err(e) => return Err(query_err(&e)),
            }
        }
    }
    if truncated {
        let _ = writeln!(
            cx.err,
            "[query: truncated at {} row(s); add SQL LIMIT/WHERE or use --limit]",
            limit
        );
    }
    match fmt_of(a) {
        "json" => {
            let doc = obj(vec![
                (
                    "columns",
                    Value::Array(cols.iter().map(|c| vs_owned(c.clone())).collect()),
                ),
                ("items", Value::Array(rows)),
                ("count", jnum_u(0)),
                ("truncated", Value::Bool(truncated)),
            ]);
            // count must equal number of items
            let mut d = doc.as_object().unwrap().clone();
            d.insert(
                "count".into(),
                jnum_u(
                    d.get("items")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len() as u64)
                        .unwrap_or(0),
                ),
            );
            let _ = writeln!(cx.out, "{}", py_json(&Value::Object(d)));
        }
        "jsonl" => {
            for r in &rows {
                let _ = writeln!(cx.out, "{}", py_json(r));
            }
        }
        _ => {
            let _ = writeln!(cx.out, "{}", cols.join("\t"));
            for r in &rows {
                let cells: Vec<String> = cols
                    .iter()
                    .map(|c| match r.get(c.as_str()) {
                        Some(Value::Null) | None => String::new(),
                        Some(Value::Bool(b)) => {
                            if *b {
                                "True".into()
                            } else {
                                "False".into()
                            }
                        }
                        Some(Value::Number(n)) => n.to_string(),
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => py_json(other),
                    })
                    .collect();
                let _ = writeln!(cx.out, "{}", cells.join("\t"));
            }
        }
    }
    Ok(0)
}

// --------------------------------------------------------------------------- //
// --db variants
// --------------------------------------------------------------------------- //
pub fn db_du(a: &Args, cx: &mut Ctx) -> CmdResult {
    let conn = open_ro(&a.str("db"))?;
    let meta = db_meta(&conn);
    let root = meta.get("root").cloned().unwrap_or_default();
    let depth = a.int_or("depth", 0).max(0) as usize;
    let top = a.int_or("top", 30);
    let is_nt = root.contains('\\') || (root.len() > 1 && root.as_bytes()[1] == b':');
    let depth_of = |p: &str| -> usize {
        if p == root {
            return 0;
        }
        let rel: &str = if p.starts_with(&root) {
            &p[root.len()..]
        } else {
            p
        };
        let rel = rel.trim_matches(|c| c == '\\' || c == '/');
        if rel.is_empty() {
            return 0;
        }
        // count only the separator matching sep
        let c = if is_nt {
            rel.matches('\\').count()
        } else {
            rel.matches('/').count()
        };
        c + 1
    };

    let mut local: indexmap::IndexMap<String, Pair> = indexmap::IndexMap::new();
    local.insert(root.clone(), (0, 0));
    {
        let mut stmt = conn
            .prepare("SELECT path, kind, size FROM entries")
            .map_err(|e| format!("ff: {}", e))?;
        let mut rs = stmt.query([]).map_err(|e| format!("ff: {}", e))?;
        let mut row_ix = 0usize;
        while let Ok(Some(r)) = rs.next() {
            row_ix += 1;
            if row_ix.is_multiple_of(4096) && crate::mcp::cancel_requested() {
                return Ok(1);
            }
            let path: String = r.get(0).unwrap_or_default();
            let kind: i64 = r.get(1).unwrap_or(0);
            let size: i64 = r.get(2).unwrap_or(0);
            if kind == 1 {
                local.entry(path).or_insert((0, 0));
                continue;
            }
            let parent = dirname_str(&path);
            let e = local.entry(parent).or_insert((0, 0));
            e.0 += size.max(0) as u64;
            e.1 += 1;
        }
    }
    let rolled = rollup(&local);
    let (rb, rf) = rolled.get(&root).copied().unwrap_or((0, 0));
    let mut rows: Vec<Value> = vec![obj(vec![
        ("path", vs_owned(root.clone())),
        ("bytes", jnum_u(rb)),
        ("files", jnum_u(rf)),
        ("size_h", vs_owned(human(rb))),
    ])];
    let mut truncated = false;
    if depth >= 1 {
        let mut sub: Vec<(&String, &Pair)> = rolled
            .iter()
            .filter(|(k, _)| *k != &root && depth_of(k) <= depth)
            .collect();
        sub.sort_by_key(|x| std::cmp::Reverse(x.1 .0));
        if top > 0 {
            if sub.len() > top as usize {
                truncated = true;
            }
            sub.truncate(top as usize);
        }
        for (k, v) in sub {
            rows.push(obj(vec![
                ("path", vs_owned(k.clone())),
                ("bytes", jnum_u(v.0)),
                ("files", jnum_u(v.1)),
                ("size_h", vs_owned(human(v.0))),
            ]));
        }
    }
    let summary = obj(vec![
        ("path", vs_owned(root.clone())),
        ("bytes", jnum_u(rb)),
        ("files", jnum_u(rf)),
        ("db", vs_owned(a.str("db"))),
        ("status", vs_owned("index".to_string())),
        ("truncated", Value::Bool(truncated)),
    ]);
    emit_rows(
        cx.out,
        a,
        &rows,
        Some(&summary),
        &["path", "bytes", "files"],
        &mut |w, rows, _| {
            if let Some(r0) = rows.first() {
                let _ = writeln!(
                    w,
                    "{}\t{}\t{}",
                    r0.get("bytes").map(|v| v.to_string()).unwrap_or_default(),
                    r0.get("files").map(|v| v.to_string()).unwrap_or_default(),
                    r0.get("path").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
            for r in &rows[1..] {
                let p = r.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let rel = if p.starts_with(&root) {
                    crate::fsops::relpath_str(p, &root)
                } else {
                    p.to_string()
                };
                let _ = writeln!(
                    w,
                    "{}\t{}\t{}",
                    r.get("bytes").map(|v| v.to_string()).unwrap_or_default(),
                    r.get("files").map(|v| v.to_string()).unwrap_or_default(),
                    rel
                );
            }
        },
    );
    Ok(0)
}

pub fn db_big(a: &Args, cx: &mut Ctx) -> CmdResult {
    let conn = open_ro(&a.str("db"))?;
    let top = a.int_nz("top", 30);
    if top < 0 {
        return Err(format!("ff: --top must be >= 0 (got {})", top));
    }
    let hours = a.float_nz("hours");
    let mut rows: Vec<Value> = Vec::new();
    let sql = if hours.is_some() {
        "SELECT path, size, mtime FROM entries WHERE kind=0 AND mtime >= ? ORDER BY size DESC LIMIT ?"
    } else {
        "SELECT path, size, mtime FROM entries WHERE kind=0 ORDER BY size DESC LIMIT ?"
    };
    let mut stmt = conn.prepare(sql).map_err(|e| format!("ff: {}", e))?;
    let cutoff: i64 = (now_f() - hours.unwrap_or(0.0) * 3600.0) as i64;
    let mapper = |r: &rusqlite::Row| -> rusqlite::Result<(String, i64, i64)> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    };
    let qlimit = top.saturating_add(1);
    let mut rs = if hours.is_some() {
        stmt.query(params![cutoff, qlimit])
            .map_err(|e| format!("ff: {}", e))?
    } else {
        stmt.query(params![qlimit])
            .map_err(|e| format!("ff: {}", e))?
    };
    let mut ix = 0usize;
    while let Ok(Some(x)) = rs.next() {
        ix += 1;
        if ix.is_multiple_of(4096) && crate::mcp::cancel_requested() {
            return Ok(1);
        }
        if let Ok((p, s, m)) = mapper(x) {
            rows.push(file_row(&p, s.max(0) as u64, m));
        }
    }
    let truncated = rows.len() as i64 > top;
    if truncated {
        rows.truncate(top as usize);
    }
    let summary = obj(vec![
        ("db", vs_owned(a.str("db"))),
        ("status", vs_owned("index".to_string())),
        ("truncated", Value::Bool(truncated)),
    ]);
    emit_rows(
        cx.out,
        a,
        &rows,
        Some(&summary),
        &["path", "size", "time"],
        &mut |w, rows, s| render_file_rows(w, rows, s),
    );
    Ok(0)
}

pub fn db_recent(a: &Args, cx: &mut Ctx) -> CmdResult {
    let conn = open_ro(&a.str("db"))?;
    let top = a.int_nz("top", 100);
    if top < 0 {
        return Err(format!("ff: --top must be >= 0 (got {})", top));
    }
    let since = a.opt_str("since").filter(|s| !s.is_empty());
    let hours = a.opt_f("hours").unwrap_or(24.0);
    let cutoff: f64 = match since {
        Some(s) => parse_since(&s)?,
        None => now_f() - (if hours != 0.0 { hours } else { 24.0 }) * 3600.0,
    };
    let minb: i64 = (a.opt_f("min_size").unwrap_or(0.0) * 1048576.0) as i64;
    let mut rows: Vec<Value> = Vec::new();
    let qlimit = top.saturating_add(1);
    {
        let mut stmt = conn
            .prepare("SELECT path, size, mtime FROM entries WHERE kind=0 AND mtime >= ? AND size >= ? ORDER BY mtime DESC LIMIT ?")
            .map_err(|e| format!("ff: {}", e))?;
        let mut rs = stmt
            .query(params![cutoff as i64, minb, qlimit])
            .map_err(|e| format!("ff: {}", e))?;
        let mut ix = 0usize;
        while let Ok(Some(x)) = rs.next() {
            ix += 1;
            if ix.is_multiple_of(4096) && crate::mcp::cancel_requested() {
                return Ok(1);
            }
            let p: String = x.get(0).unwrap_or_default();
            let s: i64 = x.get(1).unwrap_or(0);
            let m: i64 = x.get(2).unwrap_or(0);
            rows.push(file_row(&p, s.max(0) as u64, m));
        }
    }
    let truncated = rows.len() as i64 > top;
    if truncated {
        rows.truncate(top as usize);
    }
    let summary = obj(vec![
        ("db", vs_owned(a.str("db"))),
        ("status", vs_owned("index".to_string())),
        ("truncated", Value::Bool(truncated)),
    ]);
    emit_rows(
        cx.out,
        a,
        &rows,
        Some(&summary),
        &["path", "size", "time"],
        &mut |w, rows, s| render_file_rows(w, rows, s),
    );
    Ok(if rows.is_empty() { 3 } else { 0 })
}

pub fn db_find(a: &Args, cx: &mut Ctx) -> CmdResult {
    let conn = open_ro(&a.str("db"))?;
    let raw_limit = a.opt_i("limit").unwrap_or(200);
    if !(0..=100_000).contains(&raw_limit) {
        return Err(format!(
            "ff find: --limit must be between 0 and 100000 (got {})",
            raw_limit
        ));
    }
    let limit = if raw_limit == 0 { 100_000 } else { raw_limit };
    let min_size = a.opt_f("min_size").unwrap_or(0.0);
    let max_size = a.opt_f("max_size").unwrap_or(0.0);
    let days = a.opt_f("days").filter(|d| *d != 0.0);
    let ftype = a.opt_str("ftype").filter(|s| !s.is_empty());
    let name = a.opt_str("name").filter(|s| !s.is_empty());
    let detail = a.flag("detail");
    let minb = (min_size * 1048576.0) as i64;
    let maxb: Option<i64> = if max_size != 0.0 {
        Some((max_size * 1048576.0) as i64)
    } else {
        None
    };
    let cutoff: Option<f64> = days.map(|d| now_f() - d * 86400.0);
    let matcher = name.as_ref().map(|p| Glob::new(p, cfg!(windows)));

    let mut rows: Vec<Value> = Vec::new();
    let mut truncated = false;
    {
        // Push the kind / size / age filters into SQLite so non-matching rows
        // are dropped inside the scan (the basename glob stays in Rust). The
        // checks in the loop below remain as the authoritative filter: size
        // bounds only apply to files (kind != 1), and age applies to both kinds.
        let mut conds: Vec<&str> = Vec::new();
        let mut qargs: Vec<i64> = Vec::new();
        if let Some(ft) = &ftype {
            match ft.as_str() {
                "d" => conds.push("kind = 1"),
                "f" => conds.push("kind != 1"),
                _ => conds.push("0"),
            }
        }
        if min_size != 0.0 {
            conds.push("(kind = 1 OR size >= ?)");
            qargs.push(minb);
        }
        if let Some(mb) = maxb {
            conds.push("(kind = 1 OR size <= ?)");
            qargs.push(mb);
        }
        if let Some(c) = cutoff {
            conds.push("mtime >= ?");
            qargs.push(c as i64);
        }
        let mut sql = String::from("SELECT path, kind, size, mtime FROM entries");
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        sql.push_str(" ORDER BY path");
        let mut stmt = conn.prepare(&sql).map_err(|e| format!("ff: {}", e))?;
        let mut rs = stmt
            .query(rusqlite::params_from_iter(qargs.iter()))
            .map_err(|e| format!("ff: {}", e))?;
        let mut rix = 0usize;
        while let Ok(Some(x)) = rs.next() {
            rix += 1;
            if rix.is_multiple_of(4096) && crate::mcp::cancel_requested() {
                return Ok(1);
            }
            let path: String = x.get(0).unwrap_or_default();
            let kind: i64 = x.get(1).unwrap_or(0);
            let size: i64 = x.get(2).unwrap_or(0);
            let mtime: i64 = x.get(3).unwrap_or(0);
            let k = if kind == 1 { "d" } else { "f" };
            if let Some(ft) = &ftype {
                if ft != k {
                    continue;
                }
            }
            if let Some(g) = &matcher {
                if !g.is_match(&basename_str(&path)) {
                    continue;
                }
            }
            if k == "f" {
                if min_size != 0.0 && size < minb {
                    continue;
                }
                if let Some(mb) = maxb {
                    if size > mb {
                        continue;
                    }
                }
            }
            if let Some(c) = cutoff {
                if (mtime as f64) < c {
                    continue;
                }
            }
            let mut pairs: Vec<(&str, Value)> = vec![
                ("path", vs_owned(path.clone())),
                ("kind", vs_owned(k.to_string())),
            ];
            if detail {
                pairs.push(("size", jnum_i(size)));
                pairs.push(("mtime", jnum_i(mtime)));
                pairs.push(("time", vs_owned(tstr(mtime))));
            }
            rows.push(obj(pairs));
            if limit != 0 && rows.len() as i64 >= limit {
                truncated = true;
                break;
            }
        }
    }
    let summary = obj(vec![
        ("db", vs_owned(a.str("db"))),
        ("status", vs_owned("index".to_string())),
        ("truncated", Value::Bool(truncated)),
    ]);
    emit_rows(
        cx.out,
        a,
        &rows,
        Some(&summary),
        &["path", "kind", "size", "time"],
        &mut move |w, rows, _| {
            for r in rows {
                let path = r.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if detail {
                    let kind = r.get("kind").and_then(|v| v.as_str()).unwrap_or("f");
                    let size = r.get("size").map(|v| v.to_string()).unwrap_or_default();
                    let time = r.get("time").and_then(|v| v.as_str()).unwrap_or("");
                    let _ = writeln!(w, "{}\t{}\t{}\t{}", kind, size, time, path);
                } else {
                    let _ = writeln!(w, "{}", path);
                }
            }
        },
    );
    Ok(if rows.is_empty() { 3 } else { 0 })
}
