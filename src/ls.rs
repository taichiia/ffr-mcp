// ls.rs — cmd_ls / cmd_stat
use std::fs;

use serde_json::Value;

use crate::fsops::{abspath_str, mtime_secs, py_abspath};
use crate::util::{
    emit_rows, human, jnum_i, jnum_u, obj, py_oserr, tstr, vs_owned, Args, CmdResult, Ctx,
};

struct LsRow {
    name: String,
    kind: char, // d / f / l
    path: String,
    size: Option<u64>,
    mtime: i64,
    time: String,
}

pub fn cmd_ls(a: &Args, cx: &mut Ctx) -> CmdResult {
    let path = a.str("path");
    crate::fsops::reject_device_path("ls", &path)?;
    let sort = a.str("sort"); // "" if missing
    let sort = if sort.is_empty() {
        "name".to_string()
    } else {
        sort
    };
    let long = a.flag("long") || sort == "size" || sort == "time";
    let reverse = a.flag("reverse");
    let limit = a.int_or("limit", 0).max(0) as usize;
    let text = crate::util::fmt_of(a) == "text";

    let rd = match fs::read_dir(&path) {
        Ok(r) => r,
        Err(e) => return Err(format!("ff ls: {}", py_oserr(&e, &path))),
    };
    let mut rows: Vec<LsRow> = Vec::new();
    for (idx, ent) in rd.enumerate() {
        if idx % 4096 == 0 && crate::mcp::cancel_requested() {
            return Ok(1);
        }
        let e = match ent {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = e.file_name().to_string_lossy().into_owned();
        let ft = e.file_type().ok();
        let is_link = ft.as_ref().map(|t| t.is_symlink()).unwrap_or(false);
        let is_dir = ft
            .as_ref()
            .map(|t| t.is_dir() && !t.is_symlink())
            .unwrap_or(false);
        let kind = if is_link {
            'l'
        } else if is_dir {
            'd'
        } else {
            'f'
        };
        let need_path = !text || (long && is_link);
        let path_s = if need_path {
            e.path().to_string_lossy().into_owned()
        } else {
            String::new()
        };
        let mut size: Option<u64> = None;
        let mut mtime: i64 = 0;
        let mut time = String::from("-");
        if long {
            let md = if is_link {
                fs::metadata(&path_s)
            } else {
                e.metadata()
            };
            match md {
                Ok(md) => {
                    size = Some(if is_dir { 0 } else { md.len() });
                    mtime = mtime_secs(&md);
                    time = tstr(mtime);
                }
                Err(_) => {
                    size = None;
                    mtime = 0;
                    time = String::from("-");
                }
            }
        }
        rows.push(LsRow {
            name,
            kind,
            path: path_s,
            size,
            mtime,
            time,
        });
    }

    match sort.as_str() {
        "size" => rows.sort_by_key(|r| r.size.unwrap_or(0)),
        "time" => rows.sort_by_key(|r| r.mtime),
        _ => rows.sort_by_cached_key(|r| r.name.to_lowercase()),
    }
    if reverse {
        rows.reverse();
    }
    let mut truncated = false;
    if limit > 0 && rows.len() > limit {
        rows.truncate(limit);
        truncated = true;
    }

    if text {
        let out = &mut *cx.out;
        for r in &rows {
            if long {
                let kc = if r.kind == 'd' { 'd' } else { 'f' };
                match r.size {
                    Some(v) => {
                        let _ = write!(out, "{}\t{}\t{}\t", kc, v, r.time);
                    }
                    None => {
                        let _ = write!(out, "{}\tNone\t{}\t", kc, r.time);
                    }
                }
            }
            let _ = out.write_all(r.name.as_bytes());
            if r.kind == 'd' {
                let _ = out.write_all(b"/\n");
            } else if r.kind == 'l' {
                let _ = out.write_all(b"@\n");
            } else {
                let _ = out.write_all(b"\n");
            }
        }
        return Ok(0);
    }

    // JSON rows (key order mirrors ff.py: name, kind, path[, size, mtime, time])
    let jrows: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut pairs: Vec<(&str, Value)> = vec![
                ("name", vs_owned(r.name.clone())),
                ("kind", vs_owned(r.kind.to_string())),
                ("path", vs_owned(r.path.clone())),
            ];
            if long {
                pairs.push((
                    "size",
                    match r.size {
                        Some(v) => jnum_u(v),
                        None => Value::Null,
                    },
                ));
                pairs.push(("mtime", jnum_i(r.mtime)));
                pairs.push(("time", vs_owned(r.time.clone())));
            }
            obj(pairs)
        })
        .collect();
    let summary = obj(vec![
        ("path", vs_owned(abspath_str(&path))),
        ("truncated", Value::Bool(truncated)),
    ]);

    emit_rows(
        cx.out,
        a,
        &jrows,
        Some(&summary),
        &["name", "kind", "size", "time", "path"],
        &mut |w, rows, _| {
            for r in rows {
                let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let kind = r.get("kind").and_then(|v| v.as_str()).unwrap_or("f");
                let mut nm = name.to_string();
                if kind == "d" {
                    nm.push('/');
                } else if kind == "l" {
                    nm.push('@');
                }
                if long {
                    let sz = match r.get("size") {
                        Some(Value::Null) | None => "None".to_string(),
                        Some(v) => v.to_string(),
                    };
                    let time = r.get("time").and_then(|v| v.as_str()).unwrap_or("-");
                    let _ = writeln!(
                        w,
                        "{}\t{}\t{}\t{}",
                        if kind == "d" { 'd' } else { 'f' },
                        sz,
                        time,
                        nm
                    );
                } else {
                    let _ = writeln!(w, "{}", nm);
                }
            }
        },
    );
    Ok(0)
}

pub fn cmd_stat(a: &Args, cx: &mut Ctx) -> CmdResult {
    let paths = a.list("paths");
    let mut rows: Vec<Value> = Vec::new();
    for p in &paths {
        let ap = abspath_str(p);
        match fs::symlink_metadata(p) {
            Ok(st) => {
                let isd = fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false);
                let mtime = mtime_secs(&st);
                let size = st.len();
                rows.push(obj(vec![
                    ("path", vs_owned(ap)),
                    ("exists", Value::Bool(true)),
                    (
                        "kind",
                        vs_owned(if isd {
                            "d".to_string()
                        } else {
                            "f".to_string()
                        }),
                    ),
                    ("size", jnum_u(if isd { 0 } else { size })),
                    ("size_h", vs_owned(human(size))),
                    ("mtime", jnum_i(mtime)),
                    ("time", vs_owned(tstr(mtime))),
                ]));
            }
            Err(e) => {
                rows.push(obj(vec![
                    ("path", vs_owned(ap)),
                    ("exists", Value::Bool(false)),
                    ("error", vs_owned(py_oserr(&e, p))),
                ]));
            }
        }
    }
    emit_rows(
        cx.out,
        a,
        &rows,
        None,
        &["path", "exists", "kind", "size", "time"],
        &mut |w, rows, _| {
            for r in rows {
                let exists = r.get("exists").and_then(|v| v.as_bool()).unwrap_or(false);
                let path = r.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if exists {
                    let _ = writeln!(
                        w,
                        "{}\t{}\t{}\t{}",
                        r.get("kind").and_then(|v| v.as_str()).unwrap_or("f"),
                        r.get("size").map(|v| v.to_string()).unwrap_or_default(),
                        r.get("time").and_then(|v| v.as_str()).unwrap_or("-"),
                        path
                    );
                } else {
                    let _ = writeln!(w, "MISSING\t{}", path);
                }
            }
        },
    );
    let _ = py_abspath; // keep import used on all cfgs
    Ok(0)
}
