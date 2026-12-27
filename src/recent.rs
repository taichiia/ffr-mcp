// recent.rs — cmd_recent: files modified recently (BFS, --since/--hours/--min-size, budget/state)
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fs;
use std::time::Instant;

use serde_json::Value;

use crate::fsops::{
    abspath_str, classify_entry, drop_state, load_state, mtime_ns, resolve_state, save_state,
    DirQueue,
};
use crate::index::db_recent;
use crate::util::{
    emit_rows, file_row, jnum_f, jnum_i, jnum_u, now_f, obj, parse_since, render_file_rows, round2,
    vs_owned, Args, CmdResult, Ctx,
};

#[derive(PartialEq, Eq)]
pub struct RecentItem {
    pub mt: i64, // ns
    pub sz: u64,
    pub path: String,
}
impl Ord for RecentItem {
    fn cmp(&self, o: &Self) -> Ordering {
        self.mt
            .cmp(&o.mt)
            .then(self.sz.cmp(&o.sz))
            .then(self.path.cmp(&o.path))
    }
}
impl PartialOrd for RecentItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

pub fn cmd_recent(a: &Args, cx: &mut Ctx) -> CmdResult {
    if !a.str("db").is_empty() {
        return db_recent(a, cx);
    }
    let root = abspath_str(&a.str("path"));
    let top = a.int_nz("top", 100);
    let topn = top.max(0) as usize;
    let since = a.opt_str("since").filter(|s| !s.is_empty());
    let hours = a.opt_f("hours").unwrap_or(24.0);
    let min_size = a.opt_f("min_size").unwrap_or(0.0);
    let budget = crate::util::budget_arg(a)?;
    let use_state = budget.is_some() || a.opt_str("state").map(|s| !s.is_empty()).unwrap_or(false);
    let sp: Option<String> = if use_state {
        Some(resolve_state(a, "recent", &root)?)
    } else {
        None
    };
    let mut st0 = match &sp {
        Some(p) => load_state(p, "recent", &root),
        None => None,
    };

    let sig = obj(vec![
        (
            "since",
            match &since {
                Some(s) => vs_owned(s.clone()),
                None => Value::Null,
            },
        ),
        (
            "hours",
            match &since {
                Some(_) => Value::Null,
                None => jnum_f(hours),
            },
        ),
        ("min_size", jnum_f(min_size)),
        ("top", jnum_i(top)),
    ]);
    if let Some(st) = &st0 {
        if st.get("sig") != Some(&sig) {
            st0 = None;
        }
    }

    let mut heap: BinaryHeap<Reverse<RecentItem>> = BinaryHeap::new();
    let mut errors: i64 = 0;
    let mut scanned: u64 = 0;
    let mut started: f64 = now_f();
    let mut elapsed0: f64 = 0.0;
    let mut now0: f64 = now_f();
    let mut pending: Option<Vec<String>> = None;
    let cutoff: f64;

    if let Some(st) = &st0 {
        if let Some(arr) = st.get("heap").and_then(|v| v.as_array()) {
            for x in arr {
                if let Some(t) = x.as_array() {
                    if t.len() >= 3 {
                        if let (Some(mt), Some(sz), Some(p)) =
                            (t[0].as_f64(), t[1].as_u64(), t[2].as_str())
                        {
                            heap.push(Reverse(RecentItem {
                                mt: (mt * 1e9) as i64,
                                sz,
                                path: p.to_string(),
                            }));
                        }
                    }
                }
            }
        }
        errors = st.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
        scanned = st.get("scanned").and_then(|v| v.as_u64()).unwrap_or(0);
        started = st
            .get("started")
            .and_then(|v| v.as_f64())
            .unwrap_or(started);
        elapsed0 = st.get("elapsed").and_then(|v| v.as_f64()).unwrap_or(0.0);
        now0 = st.get("now0").and_then(|v| v.as_f64()).unwrap_or(now0);
        cutoff = st.get("cutoff").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if let Some(arr) = st.get("pending").and_then(|v| v.as_array()) {
            pending = Some(
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect(),
            );
        }
    } else {
        cutoff = match &since {
            Some(s) => parse_since(s)?,
            None => {
                let h = if hours != 0.0 { hours } else { 24.0 };
                now0 - h * 3600.0
            }
        };
    }
    let cutoff_ns = (cutoff * 1e9) as i64;
    let minb = (min_size * 1024.0 * 1024.0) as u64;

    let t0 = Instant::now();
    let threads = crate::fsops::par_threads();
    let mut q = DirQueue::new(&root, pending, budget);
    const DIR_BATCH: usize = 256;
    const DIR_PAR_MIN: usize = 32;
    let mut batch: Vec<String> = Vec::with_capacity(DIR_BATCH);
    loop {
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
        // Per-directory scan → None when read_dir fails, else
        // (subdirs, entry_errors, scanned_files, qualifying items of this dir).
        let scan = |d: &str| -> Option<(Vec<String>, i64, u64, Vec<RecentItem>)> {
            let rd = fs::read_dir(d).ok()?;
            let mut subdirs: Vec<String> = Vec::new();
            let mut errs: i64 = 0;
            let mut sc: u64 = 0;
            let mut top_here: BinaryHeap<Reverse<RecentItem>> = BinaryHeap::new();
            for (ent_idx, ent) in rd.enumerate() {
                if ent_idx % 1024 == 0 && crate::mcp::cancel_requested() {
                    break;
                }
                let e = match ent {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                match classify_entry(&e) {
                    Some('d') => subdirs.push(e.path().to_string_lossy().into_owned()),
                    Some(_) => {
                        let md = match e.metadata() {
                            Ok(m) => m,
                            Err(_) => {
                                errs += 1;
                                continue;
                            }
                        };
                        sc += 1;
                        let mt = mtime_ns(&md);
                        if mt < cutoff_ns || md.len() < minb {
                            continue;
                        }
                        let sz = md.len();
                        // Full Ord comparison (mtime, size, path) keeps the top-n
                        // set independent of traversal order when mtimes tie.
                        let it = RecentItem {
                            mt,
                            sz,
                            path: e.path().to_string_lossy().into_owned(),
                        };
                        if top_here.len() < topn
                            || top_here.peek().is_some_and(|Reverse(ti)| it > *ti)
                        {
                            if top_here.len() >= topn {
                                top_here.pop();
                            }
                            top_here.push(Reverse(it));
                        }
                    }
                    None => {}
                }
            }
            Some((
                subdirs,
                errs,
                sc,
                top_here.into_iter().map(|Reverse(it)| it).collect(),
            ))
        };
        let results: Vec<Option<(Vec<String>, i64, u64, Vec<RecentItem>)>> =
            if threads > 1 && batch.len() >= DIR_PAR_MIN {
                crate::fsops::par_map(&batch, threads, scan)
            } else {
                batch.iter().map(|d| scan(d.as_str())).collect()
            };
        for res in results {
            let (subdirs, errs, sc, top_here) = match res {
                Some(r) => r,
                None => {
                    errors += 1;
                    continue;
                }
            };
            for s in subdirs {
                q.push(s);
            }
            errors += errs;
            scanned += sc;
            for it in top_here {
                if heap.len() < topn || heap.peek().is_some_and(|Reverse(ti)| it > *ti) {
                    if heap.len() >= topn {
                        heap.pop();
                    }
                    heap.push(Reverse(it));
                }
            }
        }
    }
    let elapsed = elapsed0 + t0.elapsed().as_secs_f64();
    let paused = q.is_paused();
    if let Some(p) = &sp {
        if paused {
            let hl: Vec<Value> = heap
                .iter()
                .map(|Reverse(it)| {
                    Value::Array(vec![
                        jnum_f(it.mt as f64 / 1e9),
                        jnum_u(it.sz),
                        vs_owned(it.path.clone()),
                    ])
                })
                .collect();
            let st = obj(vec![
                ("v", jnum_i(2)),
                ("cmd", vs_owned("recent".to_string())),
                ("root", vs_owned(root.clone())),
                ("sig", sig.clone()),
                ("cutoff", jnum_f(cutoff)),
                (
                    "pending",
                    Value::Array(q.pending().into_iter().map(Value::String).collect()),
                ),
                ("heap", Value::Array(hl)),
                ("errors", jnum_i(errors)),
                ("scanned", jnum_u(scanned)),
                ("started", jnum_f(started)),
                ("elapsed", jnum_f(elapsed)),
                ("now0", jnum_f(now0)),
            ]);
            save_state(p, &st);
        } else {
            drop_state(p);
        }
    }

    let mut items: Vec<RecentItem> = heap.into_iter().map(|Reverse(it)| it).collect();
    items.sort_by(|x, y| {
        y.mt.cmp(&x.mt)
            .then(y.sz.cmp(&x.sz))
            .then(y.path.cmp(&x.path))
    });
    let rows: Vec<Value> = items
        .iter()
        .map(|it| file_row(&it.path, it.sz, it.mt / 1_000_000_000))
        .collect();

    let mut sm = serde_json::Map::new();
    sm.insert("path".into(), vs_owned(root.clone()));
    sm.insert("scanned_files".into(), jnum_u(scanned));
    sm.insert("errors".into(), jnum_i(errors));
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
        &rows,
        Some(&summary),
        &["path", "size", "time"],
        &mut |w, rows, s| render_file_rows(w, rows, s),
    );
    Ok(if rows.is_empty() { 3 } else { 0 })
}
