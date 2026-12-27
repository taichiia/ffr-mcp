// find.rs — cmd_find: find files/dirs by name glob / size / age (BFS, stat-free when possible)
use std::fs;
use std::time::Instant;

use serde_json::Value;

use crate::fsops::{
    abspath_str, classify_entry, drop_state, load_state, mtime_ns, resolve_state, save_state,
    DirQueue, Glob,
};
use crate::index::db_find;
use crate::util::{
    emit_rows, jnum_f, jnum_i, jnum_u, now_f, obj, round2, tstr, vs_owned, Args, CmdResult, Ctx,
};

/// Per-directory result of the parallel find scan.
struct FindDir {
    subdirs: Vec<String>,
    rows: Vec<Value>,
    errs: i64,
    scanned: u64,
}

pub fn cmd_find(a: &Args, cx: &mut Ctx) -> CmdResult {
    if !a.str("db").is_empty() {
        return db_find(a, cx);
    }
    let root = abspath_str(&a.str("path"));
    let raw_limit = a.opt_i("limit").unwrap_or(200);
    if !(0..=100_000).contains(&raw_limit) {
        return Err(format!(
            "ff find: --limit must be between 0 and 100000 (got {})",
            raw_limit
        ));
    }
    let limit = if raw_limit == 0 { 100_000 } else { raw_limit };
    let name_raw = a.opt_str("name");
    let name = name_raw.clone().filter(|s| !s.is_empty());
    let min_size = a.opt_f("min_size").unwrap_or(0.0);
    let max_size = a.opt_f("max_size").unwrap_or(0.0);
    let days_raw = a.opt_f("days");
    let days = days_raw.filter(|d| *d != 0.0);
    let ftype_raw = a.opt_str("ftype");
    let ftype = ftype_raw.clone().filter(|s| !s.is_empty());
    let detail = a.flag("detail");

    let need_size = min_size != 0.0 || max_size != 0.0;
    let need_time = days.is_some();
    let need_stat = need_size || need_time || detail;
    let cutoff_ns: Option<i64> = days.map(|d| ((now_f() - d * 86400.0) * 1e9) as i64);
    let minb = (min_size * 1048576.0) as u64;
    let maxb: Option<u64> = if max_size != 0.0 {
        Some((max_size * 1048576.0) as u64)
    } else {
        None
    };

    let budget = crate::util::budget_arg(a)?;
    let use_state = budget.is_some() || a.opt_str("state").map(|s| !s.is_empty()).unwrap_or(false);
    let sp: Option<String> = if use_state {
        Some(resolve_state(a, "find", &root)?)
    } else {
        None
    };
    let mut st0 = match &sp {
        Some(p) => load_state(p, "find", &root),
        None => None,
    };

    let sig = obj(vec![
        (
            "name",
            match &name_raw {
                Some(s) => vs_owned(s.clone()),
                None => Value::Null,
            },
        ),
        ("min_size", jnum_f(min_size)),
        ("max_size", jnum_f(max_size)),
        (
            "days",
            match days_raw {
                Some(d) => jnum_f(d),
                None => Value::Null,
            },
        ),
        (
            "ftype",
            match &ftype_raw {
                Some(s) => vs_owned(s.clone()),
                None => Value::Null,
            },
        ),
        ("limit", jnum_i(limit)),
    ]);
    if let Some(st) = &st0 {
        if st.get("sig") != Some(&sig) {
            st0 = None;
        }
    }

    let mut results: Vec<Value> = Vec::new();
    let mut errors: i64 = 0;
    let mut scanned: u64 = 0;
    let mut started: f64 = now_f();
    let mut elapsed0: f64 = 0.0;
    let mut pending: Option<Vec<String>> = None;
    if let Some(st) = &st0 {
        if let Some(arr) = st.get("results").and_then(|v| v.as_array()) {
            results = arr.clone();
        }
        errors = st.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
        scanned = st.get("scanned").and_then(|v| v.as_u64()).unwrap_or(0);
        started = st
            .get("started")
            .and_then(|v| v.as_f64())
            .unwrap_or(started);
        elapsed0 = st.get("elapsed").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if let Some(arr) = st.get("pending").and_then(|v| v.as_array()) {
            pending = Some(
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect(),
            );
        }
    }

    let matcher = name.as_ref().map(|p| Glob::new(p, cfg!(windows)));

    let t0 = Instant::now();
    let threads = crate::fsops::par_threads();
    let mut q = DirQueue::new(&root, pending, budget);
    let mut truncated = false;
    const DIR_BATCH: usize = 256;
    const DIR_PAR_MIN: usize = 32;
    // The pool scans a whole batch before merging rows; below this --limit
    // (the default is 200) stay serial so the exact early stop is preserved.
    const FIND_POOL_MIN_LIMIT: i64 = 2048;
    let mut batch: Vec<String> = Vec::with_capacity(DIR_BATCH);
    'outer: loop {
        if crate::mcp::cancel_requested() {
            return Ok(1);
        }
        batch.clear();
        while batch.len() < DIR_BATCH {
            match q.next() {
                Some(d) => batch.push(d),
                None => break,
            }
        }
        if batch.is_empty() {
            break;
        }
        // Per-directory scan → None when read_dir fails (one error), else the
        // matched rows plus the subdirectories to enqueue.  `cap` bounds the
        // rows collected in this directory (0 = unlimited).
        let scan = |d: &str, cap: i64| -> Option<FindDir> {
            let rd = fs::read_dir(d).ok()?;
            let mut fd = FindDir {
                subdirs: Vec::new(),
                rows: Vec::new(),
                errs: 0,
                scanned: 0,
            };
            for (ent_idx, ent) in rd.enumerate() {
                if ent_idx % 1024 == 0 && crate::mcp::cancel_requested() {
                    break;
                }
                if cap != 0 && fd.rows.len() as i64 >= cap {
                    break;
                }
                let e = match ent {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                let k = match classify_entry(&e) {
                    Some(k) => k,
                    None => continue,
                };
                if k == 'd' {
                    fd.subdirs.push(e.path().to_string_lossy().into_owned());
                }
                fd.scanned += 1;
                if let Some(ft) = &ftype {
                    if *ft != k.to_string() {
                        continue;
                    }
                }
                if let Some(g) = &matcher {
                    if !g.is_match(&e.file_name().to_string_lossy()) {
                        continue;
                    }
                }
                let md = if need_stat {
                    match e.metadata() {
                        Ok(m) => Some(m),
                        Err(_) => continue,
                    }
                } else {
                    None
                };
                if k == 'f' {
                    if let Some(m) = &md {
                        if min_size != 0.0 && m.len() < minb {
                            continue;
                        }
                        if let Some(mb) = maxb {
                            if m.len() > mb {
                                continue;
                            }
                        }
                    }
                }
                if let (Some(cn), Some(m)) = (cutoff_ns, &md) {
                    if mtime_ns(m) < cn {
                        continue;
                    }
                }
                let mut pairs: Vec<(&str, Value)> = vec![
                    ("path", vs_owned(e.path().to_string_lossy().into_owned())),
                    ("kind", vs_owned(k.to_string())),
                ];
                if let Some(m) = &md {
                    let sz = if k == 'f' { m.len() } else { 0 };
                    let secs = mtime_ns(m) / 1_000_000_000;
                    pairs.push(("size", jnum_u(sz)));
                    pairs.push(("mtime", jnum_i(secs)));
                    pairs.push(("time", vs_owned(tstr(secs))));
                }
                fd.rows.push(obj(pairs));
            }
            Some(fd)
        };
        // Stat-free find is cheap per entry; only pay for a pool once the tree
        // is clearly large (many queued dirs or already-processed dirs).
        let big_tree = q.done >= 128 || q.q.len() >= 128;
        let pool_ok = big_tree && limit >= FIND_POOL_MIN_LIMIT;
        let merge_fd = |fd: FindDir,
                        results: &mut Vec<Value>,
                        q: &mut DirQueue,
                        errors: &mut i64,
                        scanned: &mut u64|
         -> bool {
            for s in fd.subdirs {
                q.push(s);
            }
            *errors += fd.errs;
            *scanned += fd.scanned;
            for r in fd.rows {
                results.push(r);
                if limit != 0 && results.len() as i64 >= limit {
                    return true;
                }
            }
            false
        };
        if threads > 1 && batch.len() >= DIR_PAR_MIN && pool_ok {
            let batch_res = crate::fsops::par_map(&batch, threads, |d: &str| scan(d, limit));
            for res in batch_res {
                match res {
                    Some(fd) => {
                        if merge_fd(fd, &mut results, &mut q, &mut errors, &mut scanned) {
                            truncated = true;
                            break 'outer;
                        }
                    }
                    None => errors += 1,
                }
            }
        } else {
            // Sequential: merge dir by dir so --limit stops the walk at the
            // same entry as before (no look-ahead scanning past the limit).
            for d in &batch {
                let cap = if limit == 0 {
                    0
                } else {
                    (limit - results.len() as i64).max(1)
                };
                match scan(d.as_str(), cap) {
                    Some(fd) => {
                        if merge_fd(fd, &mut results, &mut q, &mut errors, &mut scanned) {
                            truncated = true;
                            break 'outer;
                        }
                    }
                    None => errors += 1,
                }
            }
        }
    }
    let elapsed = elapsed0 + t0.elapsed().as_secs_f64();
    let paused = q.is_paused() && !truncated;
    if let Some(p) = &sp {
        if paused && !truncated {
            let st = obj(vec![
                ("v", jnum_i(2)),
                ("cmd", vs_owned("find".to_string())),
                ("root", vs_owned(root.clone())),
                ("sig", sig.clone()),
                (
                    "pending",
                    Value::Array(q.pending().into_iter().map(Value::String).collect()),
                ),
                ("results", Value::Array(results.clone())),
                ("errors", jnum_i(errors)),
                ("scanned", jnum_u(scanned)),
                ("started", jnum_f(started)),
                ("elapsed", jnum_f(elapsed)),
            ]);
            save_state(p, &st);
        } else {
            drop_state(p);
        }
    }

    let detail_flag = detail;
    let mut sm = serde_json::Map::new();
    sm.insert("path".into(), vs_owned(root.clone()));
    sm.insert("scanned_files".into(), jnum_u(scanned));
    sm.insert("errors".into(), jnum_i(errors));
    sm.insert("truncated".into(), Value::Bool(truncated));
    sm.insert("elapsed_s".into(), jnum_f(round2(elapsed)));
    sm.insert(
        "status".into(),
        vs_owned(if paused {
            "paused".to_string()
        } else {
            "complete".to_string()
        }),
    );
    if paused {
        sm.insert("pending_dirs".into(), jnum_u(q.pending().len() as u64));
        if let Some(p) = &sp {
            sm.insert("state".into(), vs_owned(p.clone()));
        }
        let _ = writeln!(
            cx.err,
            "[paused after budget: {} dirs pending; rerun same command with --budget {} --state {}]",
            q.pending().len(),
            a.opt_f("budget").map(crate::util::py_fstr).unwrap_or_default(),
            sp.clone().unwrap_or_default()
        );
    }
    let summary = Value::Object(sm);
    emit_rows(
        cx.out,
        a,
        &results,
        Some(&summary),
        &["path", "kind", "size", "time"],
        &mut move |w, rows, _| {
            for r in rows {
                let path = r.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if detail_flag {
                    let kind = r.get("kind").and_then(|v| v.as_str()).unwrap_or("f");
                    let size = match r.get("size") {
                        Some(v) => v.to_string(),
                        None => String::new(),
                    };
                    let time = match r.get("time") {
                        Some(v) => v.as_str().unwrap_or("").to_string(),
                        None => String::new(),
                    };
                    let _ = writeln!(w, "{}\t{}\t{}\t{}", kind, size, time, path);
                } else {
                    let _ = writeln!(w, "{}", path);
                }
            }
        },
    );
    Ok(if results.is_empty() { 3 } else { 0 })
}
