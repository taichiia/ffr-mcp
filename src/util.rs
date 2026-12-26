// util.rs — shared helpers: Args, value formatting, output emission (text/json/jsonl/tsv).
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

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

/// Atomically replace (or create) a file: write a fresh temp file in the same
/// directory, fsync it, then rename/replace.  On failure the original target is
/// left untouched and the temp file is removed.
pub fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.fftmp-{}-{}", fname, std::process::id(), seq));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let wr = (|| -> std::io::Result<()> {
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = wr {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(windows)]
    let out = {
        use std::os::windows::ffi::OsStrExt;
        fn wide(p: &Path) -> Vec<u16> {
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let src = wide(&tmp);
        let dst = wide(path);
        // MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
        let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0x1 | 0x8) };
        if ok == 0 {
            let e = std::io::Error::last_os_error();
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        } else {
            Ok(())
        }
    };
    #[cfg(not(windows))]
    let out = std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e
    });
    out
}

/// Read one line into `buf` without ever retaining more than `limit` bytes.
/// The remainder of an oversized line is drained from `reader`; returns
/// (bytes consumed from the stream, whether the line was truncated).
pub fn read_line_bounded<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<(usize, bool)> {
    buf.clear();
    let limit = limit.max(1);
    let mut total = 0usize;
    let mut truncated = false;
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            break;
        }
        let nl = avail.iter().position(|&b| b == b'\n');
        let n = nl.map(|p| p + 1).unwrap_or(avail.len());
        if buf.len() < limit {
            let take = std::cmp::min(n, limit - buf.len());
            buf.extend_from_slice(&avail[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
        reader.consume(n);
        total += n;
        if nl.is_some() {
            break;
        }
    }
    Ok((total, truncated))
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

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    ms: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn FileTimeToSystemTime(lpFileTime: *const FileTime, lpSystemTime: *mut SystemTime) -> i32;
    fn SystemTimeToFileTime(lpSystemTime: *const SystemTime, lpFileTime: *mut FileTime) -> i32;
    fn SystemTimeToTzSpecificLocalTime(
        lpTimeZone: *const std::ffi::c_void,
        lpUniversalTime: *const SystemTime,
        lpLocalTime: *mut SystemTime,
    ) -> i32;
    fn TzSpecificLocalTimeToSystemTime(
        lpTimeZone: *const std::ffi::c_void,
        lpLocalTime: *const SystemTime,
        lpUniversalTime: *mut SystemTime,
    ) -> i32;
}

#[cfg(windows)]
fn unix_to_filetime(secs: i64) -> Option<FileTime> {
    let ticks = (secs as i128 + 11_644_473_600i128) * 10_000_000i128;
    if ticks < 0 || ticks > u64::MAX as i128 {
        return None;
    }
    let v = ticks as u64;
    Some(FileTime {
        low: (v & 0xffff_ffff) as u32,
        high: (v >> 32) as u32,
    })
}

/// Local wall-clock text for a Unix timestamp, e.g. "2026-12-26 17:00:00".
/// Uses the Win32 time-zone APIs so DST rules match the system (no chrono dep).
#[cfg(windows)]
pub fn tstr(secs: i64) -> String {
    let Some(ft) = unix_to_filetime(secs) else {
        return "-".to_string();
    };
    unsafe {
        let mut utc = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            ms: 0,
        };
        if FileTimeToSystemTime(&ft, &mut utc) == 0 {
            return "-".to_string();
        }
        let mut loc = utc;
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut loc) == 0 {
            return "-".to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            loc.year, loc.month, loc.day, loc.hour, loc.minute, loc.second
        )
    }
}

#[cfg(not(windows))]
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[cfg(not(windows))]
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((y + if m <= 2 { 1 } else { 0 }) as i32, m, d)
}

/// Non-Windows fallback: format the timestamp as UTC.
#[cfg(not(windows))]
pub fn tstr(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        y,
        mo,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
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

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parse "YYYY-MM-DD" or "YYYY-MM-DD HH:MM[:SS]" into (y, mo, d, h, mi, s).
fn parse_fields(t: &str) -> Option<(i32, u32, u32, u32, u32, u32)> {
    let (date, time) = match t.split_once(' ') {
        Some((d, tm)) => (d, Some(tm)),
        None => (t, None),
    };
    let db = date.as_bytes();
    if db.len() != 10 || db[4] != b'-' || db[7] != b'-' {
        return None;
    }
    if !date
        .char_indices()
        .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = date[0..4].parse().ok()?;
    let mo: u32 = date[5..7].parse().ok()?;
    let d: u32 = date[8..10].parse().ok()?;
    if !(1..=12).contains(&mo) || d == 0 || d > days_in_month(y, mo) {
        return None;
    }
    let (h, mi, s) = match time {
        None => (0, 0, 0),
        Some(tm) => {
            let parts: Vec<&str> = tm.split(':').collect();
            if parts.len() != 2 && parts.len() != 3 {
                return None;
            }
            if parts
                .iter()
                .any(|p| p.is_empty() || p.len() > 2 || !p.bytes().all(|b| b.is_ascii_digit()))
            {
                return None;
            }
            let h: u32 = parts[0].parse().ok()?;
            let mi: u32 = parts[1].parse().ok()?;
            let s: u32 = if parts.len() == 3 {
                parts[2].parse().ok()?
            } else {
                0
            };
            if h > 23 || mi > 59 || s > 59 {
                return None;
            }
            (h, mi, s)
        }
    };
    Some((y, mo, d, h, mi, s))
}

/// Convert a local wall-clock date/time to Unix seconds using the system time zone.
#[cfg(windows)]
fn local_epoch(f: (i32, u32, u32, u32, u32, u32)) -> Option<i64> {
    let (y, mo, d, h, mi, s) = f;
    if !(1601..=9999).contains(&y) {
        return None;
    }
    let st = SystemTime {
        year: y as u16,
        month: mo as u16,
        day_of_week: 0,
        day: d as u16,
        hour: h as u16,
        minute: mi as u16,
        second: s as u16,
        ms: 0,
    };
    unsafe {
        let mut utc = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            ms: 0,
        };
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &st, &mut utc) == 0 {
            return None;
        }
        let mut ft = FileTime { low: 0, high: 0 };
        if SystemTimeToFileTime(&utc, &mut ft) == 0 {
            return None;
        }
        let ticks = ((ft.high as u64) << 32) | ft.low as u64;
        let secs = ticks as i128 / 10_000_000i128 - 11_644_473_600i128;
        Some(secs as i64)
    }
}

#[cfg(not(windows))]
fn local_epoch(f: (i32, u32, u32, u32, u32, u32)) -> Option<i64> {
    let (y, mo, d, h, mi, s) = f;
    Some(days_from_civil(y, mo, d) * 86400 + h as i64 * 3600 + mi as i64 * 60 + s as i64)
}

pub fn parse_since(s: &str) -> Result<f64, String> {
    let t = s.trim();
    if let Some(f) = parse_fields(t) {
        if let Some(secs) = local_epoch(f) {
            return Ok(secs as f64);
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
