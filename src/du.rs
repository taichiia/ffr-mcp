// du.rs — cmd_du (BFS with budget/state checkpointing, rollup, --db variant in index.rs)
use std::fs;
use std::time::Instant;

use indexmap::IndexMap;
use serde_json::Value;

use crate::fsops::{
    classify_entry, depth_rel, dirname_str, drop_state, load_state, resolve_state, save_state,
    DirQueue,
};
use crate::index::db_du;
use crate::util::{emit_rows, human, now_f, obj, round2, vs_owned, Args, CmdResult, Ctx};

pub type Pair = (u64, u64); // bytes, files

pub fn rollup(local: &IndexMap<String, Pair>) -> IndexMap<String, Pair> {
    let mut rolled: IndexMap<String, Pair> = local.clone();
    let mut keys: Vec<&String> = local.keys().collect();
    keys.sort_by_key(|a| std::cmp::Reverse(a.len())); // stable, longest first
    for k in keys {
        let par = dirname_str(k);
        if par != *k && rolled.contains_key(&par) {
            let v = *rolled.get(k.as_str()).unwrap();
            if let Some(e) = rolled.get_mut(&par) {
                e.0 += v.0;
                e.1 += v.1;
            }
        }
    }
    rolled
}

pub fn pair_json(p: Pair) -> Value {
    Value::Array(vec![Value::Number(p.0.into()), Value::Number(p.1.into())])
}

pub fn pair_from_json(v: &Value) -> Option<Pair> {
    let arr = v.as_array()?;
    if arr.len() < 2 {
        return None;
    }
    Some((arr[0].as_u64()?, arr[1].as_u64()?))
}

pub fn cmd_du(a: &Args, cx: &mut Ctx) -> CmdResult {
    if !a.str("db").is_empty() {
        return db_du(a, cx);
    }
    let root = crate::fsops::abspath_str(&a.str("path"));
    let depth = a.int_or("depth", 0).max(0) as usize;
    let top = a.int_or("top", 30);
    let budget = crate::util::budget_arg(a)?;
    let use_state = budget.is_some() || a.opt_str("state").map(|s| !s.is_empty()).unwrap_or(false);
    let sp: Option<String> = if use_state {
        Some(resolve_state(a, "du", &root)?)
    } else {
        None
    };
    let mut st0 = match &sp {
        Some(p) => load_state(p, "du", &root),
        None => None,
    };
    if let Some(st) = &st0 {
        if st.get("depth").and_then(|v| v.as_i64()) != Some(depth as i64) {
            st0 = None;
        }
    }

    let mut local: IndexMap<String, Pair> = IndexMap::new();
    let mut errors: i64 = 0;
    let mut started: f64 = now_f();
    let mut elapsed0: f64 = 0.0;
    let mut pending: Option<Vec<String>> = None;
    if let Some(st) = &st0 {
        if let Some(m) = st.get("local").and_then(|v| v.as_object()) {
            for (k, v) in m {
                if let Some(p) = pair_from_json(v) {
                    local.insert(k.clone(), p);
                }
            }
        }
        errors = st.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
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
        // Per-directory scan: returns None when read_dir fails (counted as one
        // error), else (subdirs, bytes, files, per-entry errors).
        let scan = |d: &str| -> Option<(Vec<String>, u64, u64, i64)> {
            let rd = fs::read_dir(d).ok()?;
            let mut subdirs: Vec<String> = Vec::new();
            let mut lb: u64 = 0;
            let mut lf: u64 = 0;
            let mut errs: i64 = 0;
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
                    Some(_) => match e.metadata() {
                        Ok(md) => {
                            lb += md.len();
                            lf += 1;
                        }
                        Err(_) => {
                            errs += 1;
                        }
                    },
                    None => {}
                }
            }
            Some((subdirs, lb, lf, errs))
        };
        let results: Vec<Option<(Vec<String>, u64, u64, i64)>> =
            if threads > 1 && batch.len() >= DIR_PAR_MIN {
                crate::fsops::par_map(&batch, threads, scan)
            } else {
                batch.iter().map(|d| scan(d.as_str())).collect()
            };
        for (i, res) in results.into_iter().enumerate() {
            match res {
                None => errors += 1,
                Some((subdirs, lb, lf, errs)) => {
                    for s in subdirs {
                        q.push(s);
                    }
                    errors += errs;
                    let cur = local.entry(batch[i].clone()).or_insert((0, 0));
                    cur.0 += lb;
                    cur.1 += lf;
                }
            }
        }
    }
    let elapsed = elapsed0 + t0.elapsed().as_secs_f64();
    let paused = q.is_paused();
    if let Some(p) = &sp {
        if paused {
            let mut lm = serde_json::Map::new();
            for (k, v) in &local {
                lm.insert(k.clone(), pair_json(*v));
            }
            let st = obj(vec![
                ("v", Value::Number(2.into())),
                ("cmd", vs_owned("du".to_string())),
                ("root", vs_owned(root.clone())),
                ("depth", Value::Number((depth as i64).into())),
                (
                    "pending",
                    Value::Array(q.pending().into_iter().map(Value::String).collect()),
                ),
                ("local", Value::Object(lm)),
                ("errors", Value::Number(errors.into())),
                ("started", crate::util::jnum_f(started)),
                ("elapsed", crate::util::jnum_f(elapsed)),
            ]);
            save_state(p, &st);
        } else {
            drop_state(p);
        }
    }

    let rolled = rollup(&local);
    let (rb, rf) = rolled.get(&root).copied().unwrap_or((0, 0));
    let mut rows: Vec<Value> = vec![obj(vec![
        ("path", vs_owned(root.clone())),
        ("bytes", Value::Number(rb.into())),
        ("files", Value::Number(rf.into())),
        ("size_h", vs_owned(human(rb))),
    ])];
    if depth >= 1 {
        let mut sub: Vec<(&String, &Pair)> = rolled
            .iter()
            .filter(|(k, _)| *k != &root && depth_rel(k, &root) <= depth)
            .collect();
        sub.sort_by_key(|x| std::cmp::Reverse(x.1 .0));
        if top > 0 {
            sub.truncate(top as usize);
        }
        for (k, v) in sub {
            rows.push(obj(vec![
                ("path", vs_owned(k.clone())),
                ("bytes", Value::Number(v.0.into())),
                ("files", Value::Number(v.1.into())),
                ("size_h", vs_owned(human(v.0))),
            ]));
        }
    }

    let mut sm = serde_json::Map::new();
    sm.insert("path".into(), vs_owned(root.clone()));
    sm.insert("bytes".into(), Value::Number(rb.into()));
    sm.insert("files".into(), Value::Number(rf.into()));
    sm.insert("errors".into(), Value::Number(errors.into()));
    sm.insert("elapsed_s".into(), crate::util::jnum_f(round2(elapsed)));
    sm.insert(
        "status".into(),
        vs_owned(if paused {
            "paused".to_string()
        } else {
            "complete".to_string()
        }),
    );
    if paused {
        sm.insert(
            "pending_dirs".into(),
            Value::Number((q.pending().len() as i64).into()),
        );
        if let Some(p) = &sp {
            sm.insert("state".into(), vs_owned(p.clone()));
        }
    }
    let summary = Value::Object(sm);

    let out = &mut *cx.out;
    let err = &mut *cx.err;
    emit_rows(
        out,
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
                let _ = writeln!(
                    w,
                    "{}\t{}\t{}",
                    r.get("bytes").map(|v| v.to_string()).unwrap_or_default(),
                    r.get("files").map(|v| v.to_string()).unwrap_or_default(),
                    crate::fsops::relpath_str(p, &root)
                );
            }
            if paused {
                let _ = writeln!(
                err,
                "[paused after budget: {} dirs pending; rerun same command with --budget {} --state {}]",
                q.pending().len(),
                a.opt_f("budget").map(|b| b.to_string()).unwrap_or_default(),
                sp.clone().unwrap_or_default()
            );
            }
        },
    );
    Ok(0)
}
