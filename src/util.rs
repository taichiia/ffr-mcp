// util.rs — shared helpers: Args, value formatting, output emission (text/json/jsonl/tsv).
use std::collections::HashMap;
use std::io::Write;

use serde_json::Value;

/// version string stored in index meta (keep ff.py v2.2 compatibility)
pub const VERSION_PY: &str = "2.2";

#[derive(Clone, Debug)]
pub enum Val {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<String>),
}

#[derive(Clone, Debug, Default)]
pub struct Args {
    pub cmd: String,
    pub v: HashMap<String, Val>,
}

impl Args {
    pub fn new(cmd: &str) -> Args {
        Args {
            cmd: cmd.to_string(),
            v: HashMap::new(),
        }
    }
    pub fn put(&mut self, k: &str, val: Val) {
        self.v.insert(k.to_string(), val);
    }
    pub fn put_str(&mut self, k: &str, s: &str) {
        self.put(k, Val::Str(s.to_string()));
    }
    pub fn put_bool(&mut self, k: &str, b: bool) {
        if b {
            self.put(k, Val::Bool(true));
        }
    }
    pub fn put_f64(&mut self, k: &str, f: Option<f64>) {
        if let Some(f) = f {
            self.put(k, Val::Float(f));
        }
    }
    pub fn put_i64(&mut self, k: &str, i: Option<i64>) {
        if let Some(i) = i {
            self.put(k, Val::Int(i));
        }
    }
    pub fn put_list(&mut self, k: &str, l: &[String]) {
        self.put(k, Val::List(l.to_vec()));
    }

    pub fn flag(&self, k: &str) -> bool {
        matches!(self.v.get(k), Some(Val::Bool(true)))
    }
    pub fn opt_str(&self, k: &str) -> Option<String> {
        match self.v.get(k) {
            Some(Val::Str(s)) => Some(s.clone()),
            Some(Val::Int(i)) => Some(i.to_string()),
            Some(Val::Float(f)) => Some(f.to_string()),
            _ => None,
        }
    }
    pub fn str(&self, k: &str) -> String {
        self.opt_str(k).unwrap_or_default()
    }
    pub fn opt_i(&self, k: &str) -> Option<i64> {
        match self.v.get(k) {
            Some(Val::Int(i)) => Some(*i),
            Some(Val::Float(f)) => Some(*f as i64),
            Some(Val::Str(s)) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }
    pub fn opt_f(&self, k: &str) -> Option<f64> {
        match self.v.get(k) {
            Some(Val::Float(f)) => Some(*f),
            Some(Val::Int(i)) => Some(*i as f64),
            Some(Val::Str(s)) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    }
    pub fn int_or(&self, k: &str, d: i64) -> i64 {
        self.opt_i(k).unwrap_or(d)
    }
    /// Python `x or default` semantics: missing or 0 -> default.
    pub fn int_nz(&self, k: &str, d: i64) -> i64 {
        match self.opt_i(k) {
            Some(0) | None => d,
            Some(v) => v,
        }
    }
    pub fn float_or(&self, k: &str, d: f64) -> f64 {
        self.opt_f(k).unwrap_or(d)
    }
    /// Python `x if x else None`: missing or 0.0 -> None.
    pub fn float_nz(&self, k: &str) -> Option<f64> {
        match self.opt_f(k) {
            Some(v) if v != 0.0 => Some(v),
            _ => None,
        }
    }
    pub fn list(&self, k: &str) -> Vec<String> {
        match self.v.get(k) {
            Some(Val::List(l)) => l.clone(),
            Some(Val::Str(s)) => vec![s.clone()],
            _ => Vec::new(),
        }
    }
}

/// Validate --budget (seconds): must be finite and in 0..=86400; 0 means no budget.
pub fn budget_arg(a: &Args) -> Result<Option<f64>, String> {
    match a.opt_f("budget") {
        None => Ok(None),
        Some(b) => {
            if !b.is_finite() || b < 0.0 || b > 86400.0 {
                return Err(format!(
                    "ff: --budget must be a finite number of seconds in 0..86400 (got {})",
                    b
                ));
            }
            Ok(if b == 0.0 { None } else { Some(b) })
        }
    }
}

pub struct Ctx<'a> {
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
}

pub type CmdResult = Result<i32, String>;

// --------------------------------------------------------------------------- //
// formatting helpers (mirror ff.py)
// --------------------------------------------------------------------------- //
pub fn human(n: u64) -> String {
    if n < 1024 {
        return format!("{}B", n);
    }
    let mut x = n as f64 / 1024.0;
    for u in ["KB", "MB", "GB", "TB", "PB"] {
        if x < 1024.0 {
            return format!("{:.1}{}", x, u);
        }
        x /= 1024.0;
    }
    format!("{:.1}EB", x)
}

pub fn tstr(secs: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(secs, 0).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => "-".to_string(),
    }
}

/// Python time.strftime("%Y-%m-%d %H:%M:%S", time.localtime()) for "now".
pub fn now_tstr() -> String {
    tstr(now_secs())
}

pub fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_f() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn parse_since(s: &str) -> Result<f64, String> {
    use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
    let t = s.trim();
    let ndt: Option<NaiveDateTime> = NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S")
        .ok()
        .or_else(|| NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M").ok())
        .or_else(|| {
            NaiveDate::parse_from_str(t, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
        });
    if let Some(n) = ndt {
        if let Some(dt) = Local.from_local_datetime(&n).earliest() {
            return Ok(dt.timestamp() as f64);
        }
    }
    Err(format!(
        "ff: bad --since value: '{}' (use 'YYYY-MM-DD' or 'YYYY-MM-DD HH:MM')",
        t
    ))
}

/// Python's OSError text: "[Errno N] msg: 'path'" (Unix) / "[WinError N] msg: 'path'" (Windows)
pub fn py_oserr(e: &std::io::Error, path: &str) -> String {
    match e.raw_os_error() {
        Some(code) => {
            let s = e.to_string();
            let suffix = format!(" (os error {code})");
            let msg = s.strip_suffix(&suffix).unwrap_or(s.as_str());
            #[cfg(windows)]
            let (head, msg) = (format!("[WinError {code}]"), msg.trim_end_matches('.'));
            #[cfg(not(windows))]
            let (head, msg) = (format!("[Errno {code}]"), msg);
            format!("{head} {msg}: '{path}'")
        }
        None => e.to_string(),
    }
}

// --------------------------------------------------------------------------- //
// JSON output: mimic Python json.dumps(obj, ensure_ascii=False) default separators
// --------------------------------------------------------------------------- //
pub fn py_json(v: &Value) -> String {
    let mut s = String::new();
    py_json_into(v, &mut s);
    s
}

fn py_json_into(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&serde_json::to_string(&f).unwrap_or_else(|_| "null".to_string()));
            }
        }
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap()),
        Value::Array(arr) => {
            out.push('[');
            for (i, x) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_json_into(x, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap());
                out.push_str(": ");
                py_json_into(x, out);
            }
            out.push('}');
        }
    }
}

pub fn fmt_of(a: &Args) -> &'static str {
    if a.flag("json") {
        "json"
    } else if a.flag("jsonl") {
        "jsonl"
    } else if a.flag("tsv") {
        "tsv"
    } else {
        "text"
    }
}

fn tsv_cell(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => py_json(other),
    }
}

pub fn emit_rows(
    out: &mut dyn Write,
    a: &Args,
    rows: &[Value],
    summary: Option<&Value>,
    fields: &[&str],
    render: &mut dyn FnMut(&mut dyn Write, &[Value], Option<&Value>),
) {
    match fmt_of(a) {
        "json" => {
            let mut doc = serde_json::Map::new();
            doc.insert("items".to_string(), Value::Array(rows.to_vec()));
            if let Some(Value::Object(m)) = summary {
                for (k, v) in m {
                    doc.insert(k.clone(), v.clone());
                }
            }
            let _ = writeln!(out, "{}", py_json(&Value::Object(doc)));
        }
        "jsonl" => {
            for r in rows {
                let _ = writeln!(out, "{}", py_json(r));
            }
        }
        "tsv" => {
            let cols: Vec<String> = match a.opt_str("fields") {
                Some(f) if !f.is_empty() => f.split(',').map(|s| s.to_string()).collect(),
                _ => fields.iter().map(|s| s.to_string()).collect(),
            };
            let _ = writeln!(out, "{}", cols.join("\t"));
            for r in rows {
                let cells: Vec<String> = cols.iter().map(|c| tsv_cell(r.get(c.as_str()))).collect();
                let _ = writeln!(out, "{}", cells.join("\t"));
            }
        }
        _ => render(out, rows, summary),
    }
}

/// Python round(x, 2)
pub fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// Python str(float): integral floats keep a ".0" suffix (e.g. 1.0 -> "1.0").
pub fn py_fstr(x: f64) -> String {
    let s = x.to_string();
    if !s.contains('.')
        && !s.contains('e')
        && !s.contains('E')
        && !s.contains("inf")
        && !s.contains("NaN")
    {
        format!("{}.0", s)
    } else {
        s
    }
}

pub fn jnum_u(v: u64) -> Value {
    Value::Number(v.into())
}
pub fn jnum_i(v: i64) -> Value {
    Value::Number(v.into())
}
pub fn jnum_f(v: f64) -> Value {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// Build an object with keys in the given (insertion) order.
pub fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = serde_json::Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

pub fn vs(s: &str) -> Value {
    Value::String(s.to_string())
}
pub fn vs_owned(s: String) -> Value {
    Value::String(s)
}

/// ff.py file_row(): {path, size, mtime, time, size_h}
pub fn file_row(path: &str, size: u64, mtime_secs: i64) -> Value {
    obj(vec![
        ("path", vs_owned(path.to_string())),
        ("size", jnum_u(size)),
        ("mtime", jnum_i(mtime_secs)),
        ("time", vs_owned(tstr(mtime_secs))),
        ("size_h", vs_owned(human(size))),
    ])
}

/// ff.py render_file_rows: "size\ttime\tpath"
pub fn render_file_rows(w: &mut dyn Write, rows: &[Value], _s: Option<&Value>) {
    for r in rows {
        let _ = writeln!(
            w,
            "{}\t{}\t{}",
            r.get("size").map(|v| v.to_string()).unwrap_or_default(),
            r.get("time").and_then(|v| v.as_str()).unwrap_or("-"),
            r.get("path").and_then(|v| v.as_str()).unwrap_or("")
        );
    }
}

// --------------------------------------------------------------------------- //
// system program resolution: never hand a bare system-tool name to
// CreateProcess/Command/ShellExecute. Windows searches the parent's current
// directory before System32, so a planted explorer.exe/cmd.exe/curl.exe in the
// process CWD would run instead of the real tool.
// --------------------------------------------------------------------------- //
#[cfg(windows)]
fn win_known_dir(which: u32) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetWindowsDirectoryW(buf: *mut u16, size: u32) -> u32;
        fn GetSystemDirectoryW(buf: *mut u16, size: u32) -> u32;
    }
    let mut buf = [0u16; 520];
    let n = unsafe {
        if which == 0 {
            GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32)
        } else {
            GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32)
        }
    } as usize;
    if n == 0 || n >= buf.len() {
        None
    } else {
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

/// Absolute `%SystemRoot%\<name>` (e.g. explorer.exe lives in the Windows dir).
pub fn win_dir_path(name: &str) -> String {
    #[cfg(windows)]
    if let Some(d) = win_known_dir(0) {
        return format!("{}\\{}", d.trim_end_matches('\\'), name);
    }
    name.to_string()
}

/// Absolute `%SystemRoot%\System32\<name>`.
pub fn sys32_path(name: &str) -> String {
    #[cfg(windows)]
    if let Some(d) = win_known_dir(1) {
        return format!("{}\\{}", d.trim_end_matches('\\'), name);
    }
    name.to_string()
}

/// Absolute Windows PowerShell path (falls back to the bare name).
pub fn powershell_path() -> String {
    #[cfg(windows)]
    {
        let p = sys32_path("WindowsPowerShell\\v1.0\\powershell.exe");
        if std::path::Path::new(&p).is_file() {
            return p;
        }
        "powershell.exe".to_string()
    }
    #[cfg(not(windows))]
    {
        "pwsh".to_string()
    }
}

/// Resolve a non-system program (pwsh, sh, bash) against PATH manually, never
/// the CWD that CreateProcess would search first. Returns `name` unchanged when
/// it contains a path separator or is not found.
pub fn path_lookup(name: &str) -> String {
    #[cfg(windows)]
    {
        if !name.contains(['\\', '/']) {
            if let Some(path) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&path) {
                    for cand in [dir.join(name), dir.join(format!("{}.exe", name))] {
                        if cand.is_file() {
                            return cand.to_string_lossy().into_owned();
                        }
                    }
                }
            }
        }
    }
    name.to_string()
}
