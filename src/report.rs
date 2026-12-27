// report.rs — cmd_report: one-pass tree health check (totals, top dirs/files, recent, age)
use std::cmp::Ordering;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs;
use std::time::Instant;

use indexmap::IndexMap;
use serde_json::Value;

use crate::du::{pair_from_json, pair_json, rollup, Pair};
use crate::fsops::{
    abspath_str, classify_entry, depth_rel, drop_state, load_state, mtime_ns, relpath_str,
    resolve_state, save_state, DirQueue,
};
use crate::util::{
    fmt_of, human, jnum_f, jnum_i, jnum_u, now_f, obj, py_fstr, py_json, round2, tstr, vs_owned,
    Args, CmdResult, Ctx,
};

const AGE_LABELS: [&str; 5] = ["<1d", "1-7d", "7-30d", "30-365d", ">1y"];

#[derive(PartialEq, Eq)]
struct HfItem {
    sz: u64,
    path: String,
}
impl Ord for HfItem {
    fn cmp(&self, o: &Self) -> Ordering {
        self.sz.cmp(&o.sz).then(self.path.cmp(&o.path))
    }
}
impl PartialOrd for HfItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

#[derive(PartialEq, Eq)]
struct HrItem {
    mt: i64, // mtime in ns
    sz: u64,
    path: String,
}
impl Ord for HrItem {
    fn cmp(&self, o: &Self) -> Ordering {
        self.mt
            .cmp(&o.mt)
            .then(self.sz.cmp(&o.sz))
            .then(self.path.cmp(&o.path))
    }
}
impl PartialOrd for HrItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Per-directory result of the parallel report scan.
struct RepDir {
    subdirs: Vec<String>,
    errs: i64,
    lb: u64,
    lf: u64,
    hf: Vec<HfItem>,
    hr: Vec<HrItem>,
    age: [(u64, u64); 5],
    recent_n: u64,
    recent_bytes: u64,
}

fn age_idx(mt_ns: i64, now_ns: i64) -> usize {
    let age = now_ns - mt_ns;
    const D: i64 = 86_400_000_000_000;
    if age < D {
        0
    } else if age < 7 * D {
        1
    } else if age < 30 * D {
        2
    } else if age < 365 * D {
        3
    } else {
        4
    }
}

pub fn cmd_report(a: &Args, cx: &mut Ctx) -> CmdResult {
    let root = abspath_str(&a.str("path"));
    let top = a.int_nz("top", 20);
    let depth = a.opt_i("depth").unwrap_or(1);
    let hours = a.opt_f("hours").unwrap_or(24.0);
    let budget = crate::util::budget_arg(a)?;
    let use_state = budget.is_some() || a.opt_str("state").map(|s| !s.is_empty()).unwrap_or(false);
    let sp: Option<String> = if use_state {
        Some(resolve_state(a, "report", &root)?)
    } else {
        None
    };
    let mut st0 = match &sp {
        Some(p) => load_state(p, "report", &root),
        None => None,
    };
    if let Some(st) = &st0 {
        if st.get("top").and_then(|v| v.as_i64()) != Some(top)
            || st.get("depth").and_then(|v| v.as_i64()) != Some(depth)
            || st.get("hours").and_then(|v| v.as_f64()) != Some(hours)
        {
            st0 = None;
        }
    }

    let mut local: IndexMap<String, Pair> = IndexMap::new();
    let mut hf: BinaryHeap<Reverse<HfItem>> = BinaryHeap::new();
    let mut hr: BinaryHeap<Reverse<HrItem>> = BinaryHeap::new();
    let mut age: [(u64, u64); 5] = [(0, 0); 5];
    let mut recent_n: u64 = 0;
    let mut recent_bytes: u64 = 0;
    let mut errors: i64 = 0;
    let mut started: f64 = now_f();
    let mut elapsed0: f64 = 0.0;
    let mut now0: f64 = now_f();

    if let Some(st) = &st0 {
        if let Some(m) = st.get("local").and_then(|v| v.as_object()) {
            for (k, v) in m {
                if let Some(p) = pair_from_json(v) {
                    local.insert(k.clone(), p);
                }
            }
        }
        if let Some(arr) = st.get("top_files").and_then(|v| v.as_array()) {
            for x in arr {
                if let Some(t) = x.as_array() {
                    if t.len() >= 2 {
                        if let (Some(sz), Some(p)) = (t[0].as_u64(), t[1].as_str()) {
                            hf.push(Reverse(HfItem {
                                sz,
                                path: p.to_string(),
                            }));
                        }
                    }
                }
            }
        }
        if let Some(arr) = st.get("top_recent").and_then(|v| v.as_array()) {
            for x in arr {
                if let Some(t) = x.as_array() {
                    if t.len() >= 3 {
                        if let (Some(mt), Some(sz), Some(p)) =
                            (t[0].as_f64(), t[1].as_u64(), t[2].as_str())
                        {
                            hr.push(Reverse(HrItem {
                                mt: (mt * 1e9) as i64,
                                sz,
                                path: p.to_string(),
                            }));
                        }
                    }
                }
            }
        }
        if let Some(arr) = st.get("age").and_then(|v| v.as_array()) {
            for (i, x) in arr.iter().enumerate().take(5) {
                if let Some(t) = x.as_array() {
                    age[i] = (
                        t.first().and_then(|v| v.as_u64()).unwrap_or(0),
                        t.get(1).and_then(|v| v.as_u64()).unwrap_or(0),
                    );
                }
            }
        }
        recent_n = st.get("recent_n").and_then(|v| v.as_u64()).unwrap_or(0);
        recent_bytes = st.get("recent_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
        errors = st.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
        started = st
            .get("started")
            .and_then(|v| v.as_f64())
            .unwrap_or(started);
        elapsed0 = st.get("elapsed").and_then(|v| v.as_f64()).unwrap_or(0.0);
        now0 = st.get("now0").and_then(|v| v.as_f64()).unwrap_or(now0);
    }

    let now0_ns = (now0 * 1e9) as i64;
    let cut_ns = ((now0 - hours * 3600.0) * 1e9) as i64;
    let topn = top.max(0) as usize;

    let t0 = Instant::now();
    let threads = crate::fsops::par_threads();
    let mut q = DirQueue::new(&root, None.or_else(|| st0_pending(&st0)), budget);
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
        // Per-directory scan → None when read_dir fails (one error), else the
        // directory's own counters plus its top-n candidates.
        let scan = |d: &str| -> Option<RepDir> {
            let rd = fs::read_dir(d).ok()?;
            let mut r = RepDir {
                subdirs: Vec::new(),
                errs: 0,
                lb: 0,
                lf: 0,
                hf: Vec::new(),
                hr: Vec::new(),
                age: [(0, 0); 5],
                recent_n: 0,
                recent_bytes: 0,
            };
            let mut hf_heap: BinaryHeap<Reverse<HfItem>> = BinaryHeap::new();
            let mut hr_heap: BinaryHeap<Reverse<HrItem>> = BinaryHeap::new();
            for (ent_idx, ent) in rd.enumerate() {
                if ent_idx % 1024 == 0 && crate::mcp::cancel_requested() {
                    break;
                }
                let e = match ent {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                match classify_entry(&e) {
                    Some('d') => r.subdirs.push(e.path().to_string_lossy().into_owned()),
                    Some(_) => {
                        let md = match e.metadata() {
                            Ok(m) => m,
                            Err(_) => {
                                r.errs += 1;
                                continue;
                            }
                        };
                        let sz = md.len();
                        let mt = mtime_ns(&md);
                        let path = e.path().to_string_lossy().into_owned();
                        r.lb += sz;
                        r.lf += 1;
                        // Full Ord comparison keeps the top-n sets independent of
                        // traversal order when sizes / mtimes tie.
                        let fit = HfItem {
                            sz,
                            path: path.clone(),
                        };
                        if hf_heap.len() < topn || hf_heap.peek().is_some_and(|Reverse(t)| fit > *t)
                        {
                            if hf_heap.len() >= topn {
                                hf_heap.pop();
                            }
                            hf_heap.push(Reverse(fit));
                        }
                        if mt >= cut_ns {
                            r.recent_n += 1;
                            r.recent_bytes += sz;
                        }
                        let rit = HrItem { mt, sz, path };
                        if hr_heap.len() < topn || hr_heap.peek().is_some_and(|Reverse(t)| rit > *t)
                        {
                            if hr_heap.len() >= topn {
                                hr_heap.pop();
                            }
                            hr_heap.push(Reverse(rit));
                        }
                        let b = age_idx(mt, now0_ns);
                        r.age[b].0 += sz;
                        r.age[b].1 += 1;
                    }
                    None => {}
                }
            }
            r.hf = hf_heap.into_iter().map(|Reverse(it)| it).collect();
            r.hr = hr_heap.into_iter().map(|Reverse(it)| it).collect();
            Some(r)
        };
        let results: Vec<Option<RepDir>> = if threads > 1 && batch.len() >= DIR_PAR_MIN {
            crate::fsops::par_map(&batch, threads, scan)
        } else {
            batch.iter().map(|d| scan(d.as_str())).collect()
        };
        for (i, res) in results.into_iter().enumerate() {
            let r = match res {
                Some(r) => r,
                None => {
                    errors += 1;
                    continue;
                }
            };
            let RepDir {
                subdirs,
                errs,
                lb,
                lf,
                hf: dhf,
                hr: dhr,
                age: dage,
                recent_n: drn,
                recent_bytes: drb,
            } = r;
            for s in subdirs {
                q.push(s);
            }
            errors += errs;
            for b in 0..5 {
                age[b].0 += dage[b].0;
                age[b].1 += dage[b].1;
            }
            recent_n += drn;
            recent_bytes += drb;
            for it in dhf {
                if hf.len() < topn || hf.peek().is_some_and(|Reverse(t)| it > *t) {
                    if hf.len() >= topn {
                        hf.pop();
                    }
                    hf.push(Reverse(it));
                }
            }
            for it in dhr {
                if hr.len() < topn || hr.peek().is_some_and(|Reverse(t)| it > *t) {
                    if hr.len() >= topn {
                        hr.pop();
                    }
                    hr.push(Reverse(it));
                }
            }
            let cur = local.entry(batch[i].clone()).or_insert((0, 0));
            cur.0 += lb;
            cur.1 += lf;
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
            let hfl: Vec<Value> = hf
                .iter()
                .map(|Reverse(it)| Value::Array(vec![jnum_u(it.sz), vs_owned(it.path.clone())]))
                .collect();
            let hrl: Vec<Value> = hr
                .iter()
                .map(|Reverse(it)| {
                    Value::Array(vec![
                        jnum_f(it.mt as f64 / 1e9),
                        jnum_u(it.sz),
                        vs_owned(it.path.clone()),
                    ])
                })
                .collect();
            let agel: Vec<Value> = age.iter().map(|&(b, f)| pair_json((b, f))).collect();
            let st = obj(vec![
                ("v", jnum_i(2)),
                ("cmd", vs_owned("report".to_string())),
                ("root", vs_owned(root.clone())),
                ("top", jnum_i(top)),
                ("depth", jnum_i(depth)),
                ("hours", jnum_f(hours)),
                (
                    "pending",
                    Value::Array(q.pending().into_iter().map(Value::String).collect()),
                ),
                ("local", Value::Object(lm)),
                ("top_files", Value::Array(hfl)),
                ("top_recent", Value::Array(hrl)),
                ("age", Value::Array(agel)),
                ("recent_n", jnum_u(recent_n)),
                ("recent_bytes", jnum_u(recent_bytes)),
                ("errors", jnum_i(errors)),
                ("started", jnum_f(started)),
                ("elapsed", jnum_f(elapsed)),
                ("now0", jnum_f(now0)),
            ]);
            save_state(p, &st);
        } else {
            drop_state(p);
        }
    }

    let rolled = rollup(&local);
    let (rb, rf) = rolled.get(&root).copied().unwrap_or((0, 0));

    let mut sub: Vec<(&String, &Pair)> = rolled
        .iter()
        .filter(|(k, _)| *k != &root && depth_rel(k, &root) <= depth.max(0) as usize)
        .collect();
    sub.sort_by_key(|x| std::cmp::Reverse(x.1 .0));
    let top_dirs: Vec<Value> = sub
        .iter()
        .take(topn)
        .map(|(k, v)| {
            obj(vec![
                ("path", vs_owned((*k).clone())),
                ("bytes", jnum_u(v.0)),
                ("files", jnum_u(v.1)),
            ])
        })
        .collect();

    let mut hfv: Vec<HfItem> = hf.into_iter().map(|Reverse(it)| it).collect();
    hfv.sort_by(|x, y| y.sz.cmp(&x.sz).then(y.path.cmp(&x.path)));
    let mut tf_rows: Vec<Value> = Vec::new();
    for it in &hfv {
        let mt = fs::metadata(&it.path).map(|m| mtime_ns(&m)).unwrap_or(0);
        tf_rows.push(obj(vec![
            ("path", vs_owned(it.path.clone())),
            ("size", jnum_u(it.sz)),
            ("mtime", jnum_i(mt / 1_000_000_000)),
            ("time", vs_owned(tstr(mt / 1_000_000_000))),
        ]));
    }
    let mut hrv: Vec<HrItem> = hr.into_iter().map(|Reverse(it)| it).collect();
    hrv.sort_by(|x, y| {
        y.mt.cmp(&x.mt)
            .then(y.sz.cmp(&x.sz))
            .then(y.path.cmp(&x.path))
    });
    let rec_rows: Vec<Value> = hrv
        .iter()
        .map(|it| {
            obj(vec![
                ("path", vs_owned(it.path.clone())),
                ("size", jnum_u(it.sz)),
                ("mtime", jnum_i(it.mt / 1_000_000_000)),
                ("time", vs_owned(tstr(it.mt / 1_000_000_000))),
            ])
        })
        .collect();
    let age_rows: Vec<Value> = (0..5)
        .map(|i| {
            obj(vec![
                ("bucket", vs_owned(AGE_LABELS[i].to_string())),
                ("bytes", jnum_u(age[i].0)),
                ("files", jnum_u(age[i].1)),
            ])
        })
        .collect();

    let mut doc = serde_json::Map::new();
    doc.insert("items".into(), Value::Array(tf_rows.clone()));
    doc.insert("root".into(), vs_owned(root.clone()));
    doc.insert(
        "status".into(),
        vs_owned(if paused {
            "paused".to_string()
        } else {
            "complete".to_string()
        }),
    );
    doc.insert("bytes".into(), jnum_u(rb));
    doc.insert("files".into(), jnum_u(rf));
    doc.insert("dirs_scanned".into(), jnum_u(q.done));
    doc.insert("errors".into(), jnum_i(errors));
    doc.insert("elapsed_s".into(), jnum_f(round2(elapsed)));
    doc.insert("top_dirs".into(), Value::Array(top_dirs));
    doc.insert("top_files".into(), Value::Array(tf_rows.clone()));
    doc.insert(
        "recent".into(),
        obj(vec![
            ("hours", jnum_f(hours)),
            ("count", jnum_u(recent_n)),
            ("bytes", jnum_u(recent_bytes)),
            ("items", Value::Array(rec_rows)),
        ]),
    );
    doc.insert("age".into(), Value::Array(age_rows));
    if paused {
        doc.insert("pending_dirs".into(), jnum_u(q.pending().len() as u64));
        if let Some(p) = &sp {
            doc.insert("state".into(), vs_owned(p.clone()));
        }
    }
    let doc = Value::Object(doc);

    match fmt_of(a) {
        "json" => {
            let _ = writeln!(cx.out, "{}", py_json(&doc));
        }
        "jsonl" => {
            for r in &tf_rows {
                let _ = writeln!(cx.out, "{}", py_json(r));
            }
        }
        "tsv" => {
            let _ = writeln!(cx.out, "path\tsize\tmtime");
            for r in &tf_rows {
                let _ = writeln!(
                    cx.out,
                    "{}\t{}\t{}",
                    r.get("path").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("size").map(|v| v.to_string()).unwrap_or_default(),
                    r.get("mtime").map(|v| v.to_string()).unwrap_or_default()
                );
            }
        }
        _ => {
            let w = &mut *cx.out;
            let _ = writeln!(w, "root\t{}", root);
            let _ = writeln!(
                w,
                "status\t{}\tbytes={}\tfiles={}\tdirs_scanned={}\terrors={}\telapsed={:.2}s",
                if paused { "paused" } else { "complete" },
                rb,
                rf,
                q.done,
                errors,
                elapsed
            );
            if let Some(td) = doc.get("top_dirs").and_then(|v| v.as_array()) {
                for d in td {
                    let p = d.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let _ = writeln!(
                        w,
                        "dir\t{}\t{}\t{}",
                        d.get("bytes").map(|v| v.to_string()).unwrap_or_default(),
                        d.get("files").map(|v| v.to_string()).unwrap_or_default(),
                        relpath_str(p, &root)
                    );
                }
            }
            for r in &tf_rows {
                let _ = writeln!(
                    w,
                    "big\t{}\t{}\t{}",
                    r.get("size").map(|v| v.to_string()).unwrap_or_default(),
                    r.get("time").and_then(|v| v.as_str()).unwrap_or("-"),
                    r.get("path").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
            let _ = writeln!(
                w,
                "recent\thours={}\tfiles={}\tbytes={}",
                py_fstr(hours),
                recent_n,
                recent_bytes
            );
            if let Some(rec) = doc
                .get("recent")
                .and_then(|v| v.get("items"))
                .and_then(|v| v.as_array())
            {
                for r in rec {
                    let _ = writeln!(
                        w,
                        "rec\t{}\t{}\t{}",
                        r.get("size").map(|v| v.to_string()).unwrap_or_default(),
                        r.get("time").and_then(|v| v.as_str()).unwrap_or("-"),
                        r.get("path").and_then(|v| v.as_str()).unwrap_or("")
                    );
                }
            }
            let age_s: Vec<String> = (0..5)
                .map(|i| format!("{}:{}f/{}", AGE_LABELS[i], age[i].1, human(age[i].0)))
                .collect();
            let _ = writeln!(w, "age\t{}", age_s.join("\t"));
            if paused {
                let _ = writeln!(
                    cx.err,
                    "[paused after budget: {} dirs pending; rerun same command with --budget {} --state {}]",
                    q.pending().len(),
                    a.opt_f("budget").map(py_fstr).unwrap_or_default(),
                    sp.clone().unwrap_or_default()
                );
            }
        }
    }
    Ok(0)
}

fn st0_pending(st0: &Option<Value>) -> Option<Vec<String>> {
    let st = st0.as_ref()?;
    let arr = st.get("pending")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect(),
    )
}
