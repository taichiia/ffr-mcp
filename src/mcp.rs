// mcp.rs — MCP stdio server (JSON-RPC), call TOOL, tools; tool argument conversion.
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Map, Value};

use crate::util::{obj, py_json, Args, Ctx, Val};
use crate::VERSION;

const TOOLS_JSON: &str = include_str!("mcp_tools.json");

/// Hard limits for the MCP stdio server: one request line, one tool result
/// text, and concurrent tools/call workers. These keep a misbehaving or
/// malicious client from exhausting server memory.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESULT_BYTES: usize = 2 * 1024 * 1024;
const MAX_BATCH_CALLS: usize = 32;
const MAX_INFLIGHT: usize = 8;

thread_local! {
    /// Cancel token of the tool call running on this thread (MCP workers only).
    static CANCEL_FLAG: std::cell::RefCell<Option<Arc<AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
}

/// True when the current MCP tool call was cancelled via notifications/cancelled.
pub fn cancel_requested() -> bool {
    CANCEL_FLAG.with(|c| {
        c.borrow()
            .as_ref()
            .map(|a| a.load(Ordering::Relaxed))
            .unwrap_or(false)
    })
}

/// Cancel token for the current tool call (clone into helper threads).
pub fn current_cancel() -> Option<Arc<AtomicBool>> {
    CANCEL_FLAG.with(|c| c.borrow().clone())
}

/// Adopt a cancel token on a helper thread. Thread-locals are not inherited, so
/// workers spawned by a tool call must call this with `current_cancel()` to make
/// `cancel_requested()` (and nested parallelism) work inside them.
pub fn set_current_cancel(token: Option<Arc<AtomicBool>>) {
    CANCEL_FLAG.with(|c| *c.borrow_mut() = token);
}

/// Writer that retains at most `cap` bytes but counts everything written.
struct CappedBuf {
    buf: Vec<u8>,
    cap: usize,
    total: u64,
}

impl CappedBuf {
    fn new(cap: usize) -> CappedBuf {
        CappedBuf {
            buf: Vec::new(),
            cap,
            total: 0,
        }
    }
    fn truncated(&self) -> bool {
        self.total > self.buf.len() as u64
    }
}

impl Write for CappedBuf {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.total += data.len() as u64;
        if self.buf.len() < self.cap {
            let take = std::cmp::min(self.cap - self.buf.len(), data.len());
            self.buf.extend_from_slice(&data[..take]);
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Cap one tool result text at MAX_RESULT_BYTES (on a char boundary) and
/// append a marker when anything was dropped.
fn cap_result(text: String, produced: Option<u64>) -> String {
    let orig = text.len();
    let over = orig > MAX_RESULT_BYTES;
    let mut s = text;
    if over {
        let mut cut = MAX_RESULT_BYTES;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    if over || produced.is_some() {
        let p = produced.unwrap_or(orig as u64).max(s.len() as u64);
        s.push_str(&format!(
            "\n[ffr-mcp: output truncated: {} bytes produced, showing at most {} bytes; narrow the request]",
            p, MAX_RESULT_BYTES
        ));
    }
    s
}

/// Item shown to the client for one batch entry.
fn batch_item(tool: &str, ok: bool, code: i32, text: &str, truncated: bool) -> Value {
    obj(vec![
        ("tool", Value::String(tool.to_string())),
        ("ok", Value::Bool(ok)),
        ("code", Value::Number(code.into())),
        ("text", Value::String(text.to_string())),
        ("truncated", Value::Bool(truncated)),
    ])
}

fn batch_item_len(tool: &str, ok: bool, code: i32, text: &str, truncated: bool) -> usize {
    py_json(&batch_item(tool, ok, code, text, truncated)).len()
}

fn batch_doc(results: Vec<Value>, truncated: bool) -> Value {
    obj(vec![
        ("results", Value::Array(results)),
        ("truncated", Value::Bool(truncated)),
    ])
}

/// Keep echoed tool names safe and small: control characters become '.', and
/// the JSON-escaped content is capped at 128 bytes, so a malformed tool name
/// cannot blow the batch JSON budget (escape expansion) or leak control bytes.
fn clip_tool_name(tool: &str) -> String {
    const MAX_JSON_CONTENT: usize = 128;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in tool.chars() {
        let c = if ch.is_control() { '.' } else { ch };
        let cost = match c {
            '"' | '\\' => 2,
            _ => c.len_utf8(),
        };
        if used + cost > MAX_JSON_CONTENT {
            out.push_str("...");
            break;
        }
        out.push(c);
        used += cost;
    }
    out
}

/// Fit a batch item's text into `avail` serialized bytes. Returns the (possibly
/// truncated) text and whether truncation happened. The caller reserves enough
/// tail space that an empty item always fits.
fn fit_batch_text(tool: &str, ok: bool, code: i32, text: &str, avail: usize) -> (String, bool) {
    if batch_item_len(tool, ok, code, text, false) <= avail {
        return (text.to_string(), false);
    }
    if batch_item_len(tool, ok, code, text, true) <= avail {
        return (text.to_string(), true);
    }
    let mut lo = 0usize;
    let mut hi = text.len();
    while hi - lo > 1 {
        let mut mid = lo + (hi - lo) / 2;
        while mid > lo && !text.is_char_boundary(mid) {
            mid -= 1;
        }
        if mid == lo {
            let mut nb = lo + 1;
            while nb < hi && !text.is_char_boundary(nb) {
                nb += 1;
            }
            if nb >= hi {
                break;
            }
            mid = nb;
        }
        if batch_item_len(tool, ok, code, &text[..mid], true) <= avail {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (text[..lo].to_string(), true)
}

pub fn tools_value() -> Value {
    serde_json::from_str(TOOLS_JSON).unwrap()
}

// --------------------------------------------------------------------------- //
// Python-like value coercion for tool arguments
// --------------------------------------------------------------------------- //
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn jint(v: &Value) -> Result<i64, String> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(f) = n.as_f64() {
                Ok(f as i64)
            } else {
                Err(format!("invalid literal for int() with base 10: '{}'", n))
            }
        }
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("invalid literal for int() with base 10: '{}'", s)),
        _ => {
            Err("int() argument must be a string, a bytes-like object or a real number".to_string())
        }
    }
}

fn jfloat(v: &Value) -> Result<f64, String> {
    match v {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| "could not convert to float".to_string()),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("could not convert string to float: '{}'", s)),
        _ => Err("float() argument must be a string or a real number".to_string()),
    }
}

fn get_int(d: &Map<String, Value>, key: &str, default: i64) -> Result<i64, String> {
    match d.get(key) {
        None => Ok(default),
        Some(v) => {
            if !truthy(v) {
                Ok(0)
            } else {
                jint(v)
            }
        }
    }
}

fn get_bool(d: &Map<String, Value>, key: &str, default: bool) -> bool {
    match d.get(key) {
        None => default,
        Some(v) => truthy(v),
    }
}

fn get_str(d: &Map<String, Value>, key: &str) -> Option<String> {
    match d.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(py_json(other)),
    }
}

fn req_str(d: &Map<String, Value>, key: &str) -> Result<String, String> {
    match d.get(key) {
        None => Err(format!("'{}'", key)),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(format!(
            "TypeError: {} must be a string, not {}",
            key,
            py_json(other)
        )),
    }
}

fn req_any(d: &Map<String, Value>, key: &str) -> Result<Value, String> {
    match d.get(key) {
        None => Err(format!("'{}'", key)),
        Some(v) => Ok(v.clone()),
    }
}

fn py_str_elem(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        Value::Number(n) => n.to_string(),
        other => py_json(other),
    }
}

fn path_list(d: &Map<String, Value>, who: &str) -> Result<Vec<String>, String> {
    let mut pl: Vec<String> = Vec::new();
    for key in ["paths", "path"] {
        match d.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) => pl.push(s.clone()),
            Some(Value::Array(a)) => {
                for x in a {
                    pl.push(py_str_elem(x));
                }
            }
            Some(other) => pl.push(py_str_elem(other)),
        }
    }
    if pl.is_empty() {
        return Err(format!(
            "{}: provide 'paths' (array of paths) or 'path'",
            who
        ));
    }
    Ok(pl)
}

// --------------------------------------------------------------------------- //
// per-tool argument converters (mirror ff.py _mcp_* funcs)
// --------------------------------------------------------------------------- //
fn conv_ls(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("ls");
    a.put_str("path", &req_str(&d, "path")?);
    a.put_bool("long", get_bool(&d, "long", false));
    let sort = match d.get("sort") {
        None | Some(Value::Null) => "name".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => py_str_elem(v),
    };
    a.put_str("sort", &sort);
    a.put_bool("reverse", get_bool(&d, "reverse", false));
    a.put("limit", Val::Int(get_int(&d, "limit", 0)?));
    Ok(a)
}

fn conv_stat(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("stat");
    a.put_list("paths", &path_list(&d, "stat")?);
    Ok(a)
}

fn conv_du(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("du");
    a.put_str("path", &req_str(&d, "path")?);
    a.put("depth", Val::Int(get_int(&d, "depth", 0)?));
    a.put("top", Val::Int(get_int(&d, "top", 30)?));
    if let Some(v) = d.get("db") {
        if !v.is_null() {
            a.put_str("db", &py_str_elem(v));
        }
    }
    if let Some(v) = d.get("budget") {
        if truthy(v) {
            a.put("budget", Val::Float(jfloat(v)?));
        }
    }
    if let Some(v) = d.get("state") {
        if !v.is_null() {
            a.put_str("state", &py_str_elem(v));
        }
    }
    Ok(a)
}

fn conv_report(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("report");
    a.put_str("path", &req_str(&d, "path")?);
    a.put("top", Val::Int(get_int(&d, "top", 20)?));
    if let Some(v) = d.get("depth") {
        if !v.is_null() {
            a.put("depth", Val::Int(jint(v)?));
        }
    }
    if let Some(v) = d.get("hours") {
        if !v.is_null() {
            a.put("hours", Val::Float(jfloat(v)?));
        }
    }
    if let Some(v) = d.get("budget") {
        if truthy(v) {
            a.put("budget", Val::Float(jfloat(v)?));
        }
    }
    if let Some(v) = d.get("state") {
        if !v.is_null() {
            a.put_str("state", &py_str_elem(v));
        }
    }
    Ok(a)
}

fn conv_big(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("big");
    a.put_str("path", &req_str(&d, "path")?);
    a.put("top", Val::Int(get_int(&d, "top", 30)?));
    if let Some(v) = d.get("hours") {
        if truthy(v) {
            a.put("hours", Val::Float(jfloat(v)?));
        }
    }
    if let Some(v) = d.get("db") {
        if !v.is_null() {
            a.put_str("db", &py_str_elem(v));
        }
    }
    if let Some(v) = d.get("budget") {
        if truthy(v) {
            a.put("budget", Val::Float(jfloat(v)?));
        }
    }
    if let Some(v) = d.get("state") {
        if !v.is_null() {
            a.put_str("state", &py_str_elem(v));
        }
    }
    Ok(a)
}

fn conv_recent(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("recent");
    a.put_str("path", &req_str(&d, "path")?);
    match d.get("hours") {
        None | Some(Value::Null) => a.put("hours", Val::Float(24.0)),
        Some(v) => a.put("hours", Val::Float(jfloat(v)?)),
    }
    if let Some(v) = d.get("since") {
        if !v.is_null() {
            a.put_str("since", &py_str_elem(v));
        }
    }
    a.put(
        "min_size",
        Val::Float(if get_bool(&d, "min_size_mb", false) {
            jfloat(d.get("min_size_mb").unwrap())?
        } else {
            0.0
        }),
    );
    a.put("top", Val::Int(get_int(&d, "top", 100)?));
    if let Some(v) = d.get("db") {
        if !v.is_null() {
            a.put_str("db", &py_str_elem(v));
        }
    }
    if let Some(v) = d.get("budget") {
        if truthy(v) {
            a.put("budget", Val::Float(jfloat(v)?));
        }
    }
    if let Some(v) = d.get("state") {
        if !v.is_null() {
            a.put_str("state", &py_str_elem(v));
        }
    }
    Ok(a)
}

fn conv_find(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("find");
    a.put_str("path", &req_str(&d, "path")?);
    match d.get("name") {
        None | Some(Value::Null) => {}
        Some(v) => a.put_str("name", &py_str_elem(v)),
    }
    let mins = d.get("min_size_mb");
    a.put(
        "min_size",
        Val::Float(if mins.map(truthy).unwrap_or(false) {
            jfloat(mins.unwrap())?
        } else {
            0.0
        }),
    );
    let maxs = d.get("max_size_mb");
    a.put(
        "max_size",
        Val::Float(if maxs.map(truthy).unwrap_or(false) {
            jfloat(maxs.unwrap())?
        } else {
            0.0
        }),
    );
    if let Some(v) = d.get("days") {
        if truthy(v) {
            a.put("days", Val::Float(jfloat(v)?));
        }
    }
    if let Some(v) = d.get("type") {
        if !v.is_null() {
            a.put_str("ftype", &py_str_elem(v));
        }
    }
    let lim = match d.get("limit") {
        None | Some(Value::Null) => 200,
        Some(v) => jint(v)?,
    };
    a.put("limit", Val::Int(lim));
    a.put_bool("detail", get_bool(&d, "detail", false));
    if let Some(v) = d.get("db") {
        if !v.is_null() {
            a.put_str("db", &py_str_elem(v));
        }
    }
    if let Some(v) = d.get("budget") {
        if truthy(v) {
            a.put("budget", Val::Float(jfloat(v)?));
        }
    }
    if let Some(v) = d.get("state") {
        if !v.is_null() {
            a.put_str("state", &py_str_elem(v));
        }
    }
    Ok(a)
}

fn conv_grep(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("grep");
    let pl = path_list(&d, "grep")?;
    a.put_str("pattern", &req_str(&d, "pattern")?);
    a.put_list("paths", &pl);
    a.put_bool("ignore_case", get_bool(&d, "ignore_case", false));
    a.put("max", Val::Int(get_int(&d, "max", 0)?));
    a.put_bool("files_only", get_bool(&d, "files_only", false));
    a.put_bool("binary", get_bool(&d, "binary", false));
    let mfs = match d.get("max_file_size_mb") {
        None | Some(Value::Null) => 64.0,
        Some(v) => jfloat(v)?,
    };
    a.put("max_file_size", Val::Float(mfs));
    Ok(a)
}

fn conv_read(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("read");
    a.put_str("path", &req_str(&d, "path")?);
    for key in ["head", "tail", "start", "lines"] {
        if let Some(v) = d.get(key) {
            if !v.is_null() {
                a.put(key, Val::Int(jint(v)?));
            }
        }
    }
    a.put_bool("number", get_bool(&d, "number", false));
    a.put_bool("all", get_bool(&d, "all", false));
    Ok(a)
}

fn conv_index(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("index");
    a.put_str("path", &req_str(&d, "path")?);
    a.put_str("db", &req_str(&d, "db")?);
    let excl: Vec<String> = match d.get("exclude") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.iter().map(py_str_elem).collect(),
        Some(Value::String(s)) => vec![s.clone()],
        Some(v) => {
            if truthy(v) {
                vec![py_str_elem(v)]
            } else {
                Vec::new()
            }
        }
    };
    a.put_list("exclude", &excl);
    a.put_bool("quiet", get_bool(&d, "quiet", false));
    Ok(a)
}

fn conv_diff(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("diff");
    a.put_str("old", &req_str(&d, "old")?);
    a.put_str("new", &req_str(&d, "new")?);
    a.put("top", Val::Int(get_int(&d, "top", 50)?));
    Ok(a)
}

fn conv_query(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("query");
    a.put_str("db", &req_str(&d, "db")?);
    a.put_str("sql", &req_str(&d, "sql")?);
    a.put("limit", Val::Int(get_int(&d, "limit", 1000)?));
    if let Some(v) = d.get("timeout") {
        if !v.is_null() {
            a.put("timeout", Val::Float(jfloat(v)?));
        }
    }
    Ok(a)
}

fn conv_watch(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("watch");
    a.put_str("path", &req_str(&d, "path")?);
    let secs = match d.get("seconds") {
        Some(v) if truthy(v) => jfloat(v)?,
        _ => 30.0,
    };
    a.put("seconds", Val::Float(secs));
    a.put("top", Val::Int(get_int(&d, "top", 30)?));
    a.put("min_delta", Val::Int(get_int(&d, "min_delta", 0)?));
    Ok(a)
}

fn conv_usn(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("usn");
    match d.get("drive") {
        None => a.put_str("drive", "C"),
        Some(Value::Null) => a.put_str("drive", "C"),
        Some(v) => a.put_str("drive", &py_str_elem(v)),
    }
    if let Some(v) = d.get("since") {
        if !v.is_null() {
            a.put_str("since", &py_str_elem(v));
        }
    }
    a.put_bool("no_paths", get_bool(&d, "no_paths", false));
    a.put("top", Val::Int(get_int(&d, "top", 500)?));
    Ok(a)
}

fn conv_restart(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("restart");
    match d.get("name") {
        None | Some(Value::Null) => {}
        Some(v) => a.put_str("name", &py_str_elem(v)),
    }
    if let Some(v) = d.get("pid") {
        if !v.is_null() {
            a.put("pid", Val::Int(jint(v)?));
        }
    }
    if let Some(v) = d.get("wait") {
        if !v.is_null() {
            a.put("wait", Val::Float(jfloat(v)?));
        }
    }
    if !get_bool(&d, "relaunch", true) {
        a.put_bool("no_relaunch", true);
    }
    a.put_bool("dry_run", get_bool(&d, "dry_run", false));
    a.put_bool("json", get_bool(&d, "json", false));
    Ok(a)
}

fn conv_update(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("update");
    let action = match d.get("action") {
        None | Some(Value::Null) => "apply".to_string(),
        Some(v) => py_str_elem(v),
    };
    match action.as_str() {
        "check" => a.put_bool("check", true),
        "apply" => {}
        "status" => a.put_bool("status", true),
        "auto" => {
            let enable = match d.get("auto") {
                None | Some(Value::Null) => true,
                Some(v) => truthy(v),
            };
            a.put_str("auto", if enable { "on" } else { "off" });
        }
        other => {
            return Err(format!(
                "unknown action '{}' (expected check, apply, status or auto)",
                other
            ))
        }
    }
    if let Some(v) = d.get("sigstore") {
        if !v.is_null() && truthy(v) {
            a.put_bool("sigstore", true);
        }
    }
    if let Some(v) = d.get("force") {
        if !v.is_null() && truthy(v) {
            a.put_bool("force", true);
        }
    }
    if let Some(v) = d.get("json") {
        if !v.is_null() && truthy(v) {
            a.put_bool("json", true);
        }
    }
    if let Some(v) = d.get("timeout") {
        if !v.is_null() {
            a.put("timeout", Val::Float(jfloat(v)?));
        }
    }
    Ok(a)
}

fn conv_fn(name: &str) -> Option<fn(&Value) -> Result<Args, String>> {
    Some(match name {
        "ls" => conv_ls,
        "stat" => conv_stat,
        "du" => conv_du,
        "report" => conv_report,
        "big" => conv_big,
        "recent" => conv_recent,
        "find" => conv_find,
        "grep" => conv_grep,
        "read" => conv_read,
        "index" => conv_index,
        "diff" => conv_diff,
        "query" => conv_query,
        "watch" => conv_watch,
        "usn" => conv_usn,
        "restart" => conv_restart,
        "update" => conv_update,
        _ => return None,
    })
}

// --------------------------------------------------------------------------- //
// Generic conversion for the host-action tools: JSON property names match the
// CLI option names (e.g. {"filter":"x","running":true} -> --filter x --running).
// --------------------------------------------------------------------------- //
const NEW_TOOLS: &[&str] = &[
    "run", "write", "cp", "mv", "rm", "mkdir", "touch", "reg", "eventlog", "svc", "net", "sysinfo",
    "handles", "windows", "clip", "screen", "schedule", "open", "fetch", "job",
];

fn conv_generic(name: &str, d: &Value) -> Result<Args, String> {
    let mut a = Args::new(name);
    // defaults the CLI spec supplies via opt_d()
    match name {
        "reg" => a.put("max", Val::Int(500)),
        "eventlog" => {
            a.put_str("log", "Application");
            a.put("max", Val::Int(50));
        }
        "fetch" => a.put("timeout", Val::Float(30.0)),
        _ => {}
    }
    if let Some(o) = d.as_object() {
        for (k, v) in o {
            match v {
                Value::Null => {}
                Value::Bool(b) => a.put_bool(k, *b),
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        a.put(k, Val::Int(i));
                    } else if let Some(f) = n.as_f64() {
                        a.put(k, Val::Float(f));
                    }
                }
                Value::String(s) => a.put_str(k, s),
                Value::Array(arr) => {
                    let mut l: Vec<String> = Vec::with_capacity(arr.len());
                    for x in arr {
                        l.push(py_str_elem(x));
                    }
                    a.put(k, Val::List(l));
                }
                Value::Object(_) => a.put_str(k, &py_json(v)),
            }
        }
    }
    Ok(a)
}

// `batch` tool: several tool calls in one MCP round trip.
fn batch_tool(arguments: &Value) -> (String, bool, i32) {
    let calls = arguments
        .get("calls")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if calls.is_empty() {
        return ("batch: calls[] is empty".to_string(), true, 1);
    }
    if calls.len() > MAX_BATCH_CALLS {
        return (
            format!(
                "batch: too many calls ({}; limit {})",
                calls.len(),
                MAX_BATCH_CALLS
            ),
            true,
            1,
        );
    }
    // Serialized-size budget: every item is fitted inside the JSON envelope so
    // the final document stays valid JSON and <= MAX_RESULT_BYTES. Truncation is
    // reported with explicit `truncated` booleans (per item and top level).
    // Reserve the actual worst-case serialized size of every remaining item
    // (longest code, ok=false, empty text) so escaping/tool-name lengths cannot
    // under-reserve and push the document over the limit.
    let n = calls.len();
    let tool_names: Vec<String> = calls
        .iter()
        .map(|c| clip_tool_name(c.get("tool").and_then(|v| v.as_str()).unwrap_or("")))
        .collect();
    let mut suffix = vec![0usize; n + 1];
    for k in (0..n).rev() {
        let min_len = batch_item_len(&tool_names[k], false, i32::MIN, "", false);
        suffix[k] = suffix[k + 1] + 2 + min_len;
    }
    let doc_overhead = py_json(&batch_doc(Vec::new(), false)).len();
    let mut results: Vec<Value> = Vec::with_capacity(n);
    let mut any_err = false;
    let mut any_truncated = false;
    let mut used = doc_overhead;
    for (i, c) in calls.iter().enumerate() {
        let tool = c.get("tool").and_then(|v| v.as_str()).unwrap_or("");
        let tool_s = &tool_names[i];
        let args = c
            .get("args")
            .or_else(|| c.get("arguments"))
            .cloned()
            .unwrap_or(Value::Object(Map::new()));
        let (text, is_err, code) = if tool == "batch" {
            ("batch: nested batch not allowed".to_string(), true, 1)
        } else {
            call_tool(tool, &args)
        };
        if is_err {
            any_err = true;
        }
        let ok = !is_err;
        let sep = if results.is_empty() { 0 } else { 2 }; // ", " separator
        let reserve_tail = suffix[i + 1];
        let avail = MAX_RESULT_BYTES.saturating_sub(used + sep + reserve_tail);
        let (fitted, truncated) = fit_batch_text(tool_s, ok, code, &text, avail);
        if truncated {
            any_truncated = true;
        }
        let item_len = batch_item_len(tool_s, ok, code, &fitted, truncated);
        used += sep + item_len;
        results.push(batch_item(tool_s, ok, code, &fitted, truncated));
    }
    let v = batch_doc(results, any_truncated);
    let out = py_json(&v);
    debug_assert!(out.len() <= MAX_RESULT_BYTES);
    (out, any_err, if any_err { 1 } else { 0 })
}

// --------------------------------------------------------------------------- //
// mcp_call
// --------------------------------------------------------------------------- //
pub fn call_tool(name: &str, arguments: &Value) -> (String, bool, i32) {
    if name == "batch" {
        // batch_tool keeps its JSON document valid and within MAX_RESULT_BYTES.
        return batch_tool(arguments);
    }
    // The MCP stdio channel IS stdin: a tool that reads host stdin would swallow the
    // JSON-RPC stream and deadlock the whole server. Reject in MCP mode (CLI keeps stdin).
    if name == "write" && arguments.get("stdin").map(truthy).unwrap_or(false) {
        return (
            "bad arguments for write: stdin=true is not available over MCP (stdin is the JSON-RPC channel); use text=... or stdin_file=PATH".to_string(),
            true,
            1,
        );
    }
    if name == "run" {
        if let Some(Value::String(s)) = arguments.get("stdin") {
            if s == "-" {
                return (
                    "bad arguments for run: stdin='-' is not available over MCP (stdin is the JSON-RPC channel); pass a literal string or stdin_file=PATH".to_string(),
                    true,
                    1,
                );
            }
        }
    }
    let a = if let Some(f) = conv_fn(name) {
        match f(arguments) {
            Ok(a) => a,
            Err(e) => return (format!("bad arguments for {}: {}", name, e), true, 1),
        }
    } else if NEW_TOOLS.contains(&name) {
        match conv_generic(name, arguments) {
            Ok(a) => a,
            Err(e) => return (format!("bad arguments for {}: {}", name, e), true, 1),
        }
    } else {
        return (format!("unknown tool: {}", name), true, 1);
    };
    let mut out = CappedBuf::new(MAX_RESULT_BYTES);
    let mut err = CappedBuf::new(MAX_RESULT_BYTES);
    let mut cx = Ctx {
        out: &mut out,
        err: &mut err,
    };
    let res = crate::dispatch(name, &a, &mut cx);
    let total = out.total + err.total;
    let produced = if out.truncated() || err.truncated() {
        Some(total)
    } else {
        None
    };
    let o = String::from_utf8_lossy(&out.buf).into_owned();
    let e = String::from_utf8_lossy(&err.buf).into_owned();
    match res {
        Ok(code) => {
            let mut text = o.trim_end_matches('\n').to_string();
            let errs = e.trim_matches('\n').to_string();
            if !errs.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&errs);
            }
            (cap_result(text, produced), false, code)
        }
        Err(msg) => {
            let text = format!("{}{}{}", o, e, msg).trim().to_string();
            (cap_result(text, produced), true, 1)
        }
    }
}

// --------------------------------------------------------------------------- //
// JSON-RPC handling
// --------------------------------------------------------------------------- //
fn result(id: Value, result: Value) -> Value {
    obj(vec![
        ("jsonrpc", Value::String("2.0".into())),
        ("id", id),
        ("result", result),
    ])
}

fn error(id: Value, code: i64, message: &str) -> Value {
    obj(vec![
        ("jsonrpc", Value::String("2.0".into())),
        ("id", id),
        (
            "error",
            obj(vec![
                ("code", Value::Number(code.into())),
                ("message", Value::String(message.into())),
            ]),
        ),
    ])
}

fn py_none_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => py_json(other),
    }
}

fn handle(msg: &Value) -> Option<Value> {
    let o = msg.as_object()?;
    let method_v = o.get("method");
    let method = method_v.and_then(|v| v.as_str()).unwrap_or("");
    let has_id = !matches!(o.get("id"), None | Some(Value::Null));
    let req_id = o.get("id").cloned().unwrap_or(Value::Null);
    let params = o.get("params").and_then(|v| v.as_object());
    match method {
        "initialize" => {
            // Negotiate only versions we actually speak; never echo arbitrary/unknown strings.
            const SUPPORTED_PROTOCOLS: &[&str] = &[
                "2026-07-28",
                "2025-11-25",
                "2025-06-18",
                "2025-03-26",
                "2024-11-05",
            ];
            const DEFAULT_PROTOCOL: &str = "2025-03-26";
            let ver = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .and_then(|s| SUPPORTED_PROTOCOLS.iter().copied().find(|k| *k == s))
                .unwrap_or(DEFAULT_PROTOCOL);
            let res = obj(vec![
                ("protocolVersion", Value::String(ver.into())),
                ("capabilities", obj(vec![("tools", obj(vec![("listChanged", Value::Bool(false))]))])),
                (
                    "serverInfo",
                    obj(vec![
                        ("name", Value::String("ff".into())),
                        ("title", Value::String("ff fast file helper".into())),
                        ("version", Value::String(VERSION.into())),
                    ]),
                ),
                (
                    "instructions",
                    Value::String("Fast file-system helper. Prefer report for a one-pass overview; use index+diff for snapshots and change tracking; pass budget+state for very large trees. Host-side tools act outside the Claude sandbox: run (execute a process and capture output), write/cp/mv/rm/mkdir/touch, reg, eventlog, svc, net, sysinfo, handles, windows, clip, screen, schedule, open, fetch, job (background), batch (several calls in one round trip), restart (kill+relaunch a host app by name, e.g. claude/codex), update (check/apply a signed ffr self-update).".into()),
                ),
            ]);
            Some(result(req_id, res))
        }
        "ping" => Some(result(req_id, obj(vec![]))),
        "tools/list" => Some(result(req_id, obj(vec![("tools", tools_value())]))),
        "tools/call" => {
            let name = params
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let arguments = params
                .and_then(|p| p.get("arguments"))
                .cloned()
                .unwrap_or(Value::Object(Map::new()));
            let (text, is_err, _code) = call_tool(name, &arguments);
            let res = obj(vec![
                (
                    "content",
                    Value::Array(vec![obj(vec![
                        ("type", Value::String("text".into())),
                        ("text", Value::String(text)),
                    ])]),
                ),
                ("isError", Value::Bool(is_err)),
            ]);
            Some(result(req_id, res))
        }
        "resources/list" => Some(result(
            req_id,
            obj(vec![("resources", Value::Array(vec![]))]),
        )),
        "prompts/list" => Some(result(req_id, obj(vec![("prompts", Value::Array(vec![]))]))),
        "logging/setLevel" => Some(result(req_id, obj(vec![]))),
        _ => {
            if method.starts_with("notifications/") {
                return None;
            }
            if !has_id {
                return None;
            }
            let m = py_none_str(method_v);
            Some(error(req_id, -32601, &format!("method not found: {}", m)))
        }
    }
}

fn write_msg(v: &Value) {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let _ = writeln!(out, "{}", py_json(v));
    let _ = out.flush();
}

enum LineRead {
    Eof,
    Line,
    TooLong,
}

/// Read one newline-terminated line into `buf`, refusing lines longer than
/// `limit` bytes (the rest of an oversized line is drained and discarded).
fn read_line_limited(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    limit: usize,
) -> io::Result<LineRead> {
    loop {
        let (n, nl, fits) = {
            let available = match reader.fill_buf() {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if available.is_empty() {
                return Ok(if buf.is_empty() {
                    LineRead::Eof
                } else {
                    LineRead::Line
                });
            }
            let pos = available.iter().position(|b| *b == b'\n');
            let n = pos.map(|p| p + 1).unwrap_or(available.len());
            let fits = buf.len() + n <= limit;
            if fits {
                buf.extend_from_slice(&available[..n]);
            }
            (n, pos, fits)
        };
        if !fits {
            // Oversized line: drop everything and drain through the next newline.
            buf.clear();
            reader.consume(n);
            if nl.is_some() {
                return Ok(LineRead::TooLong);
            }
            loop {
                let (m, done) = {
                    let a2 = match reader.fill_buf() {
                        Ok(b) => b,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    };
                    if a2.is_empty() {
                        return Ok(LineRead::TooLong);
                    }
                    match a2.iter().position(|b| *b == b'\n') {
                        Some(p) => (p + 1, true),
                        None => (a2.len(), false),
                    }
                };
                reader.consume(m);
                if done {
                    return Ok(LineRead::TooLong);
                }
            }
        }
        reader.consume(n);
        if nl.is_some() {
            return Ok(LineRead::Line);
        }
    }
}

pub fn run_mcp_server() -> i32 {
    // Detached, delayed update check: never blocks startup or tool calls.
    crate::update::start_background_check();
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let inflight: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        // Reap finished worker handles so the list does not grow without bound.
        let mut k = 0usize;
        while k < workers.len() {
            if workers[k].is_finished() {
                let h = workers.remove(k);
                let _ = h.join();
            } else {
                k += 1;
            }
        }
        buf.clear();
        let st = match read_line_limited(&mut reader, &mut buf, MAX_REQUEST_BYTES) {
            Ok(s) => s,
            Err(_) => break,
        };
        match st {
            LineRead::Eof => break,
            LineRead::TooLong => {
                write_msg(&error(
                    Value::Null,
                    -32600,
                    &format!("request too large (line limit {} bytes)", MAX_REQUEST_BYTES),
                ));
                continue;
            }
            LineRead::Line => {}
        }
        let s = String::from_utf8_lossy(&buf);
        let t = s.trim();
        if t.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(t) {
            Ok(v) => v,
            Err(_) => {
                write_msg(&error(Value::Null, -32700, "parse error"));
                continue;
            }
        };
        if let Value::Array(arr) = msg {
            let mut outs: Vec<Value> = Vec::new();
            for m in &arr {
                if !m.is_object() {
                    outs.push(error(Value::Null, -32600, "invalid request"));
                    continue;
                }
                if m.get("method").and_then(|v| v.as_str()) == Some("tools/call") {
                    // tools/call runs async and cancellable; reject it in a batch so
                    // a batch cannot block the server event loop.
                    let id = m.get("id").cloned().unwrap_or(Value::Null);
                    outs.push(error(
                        id,
                        -32600,
                        "tools/call is not allowed inside a JSON-RPC batch",
                    ));
                    continue;
                }
                if let Some(r) = handle(m) {
                    outs.push(r);
                }
            }
            if !outs.is_empty() {
                write_msg(&Value::Array(outs));
            }
            continue;
        }
        if !msg.is_object() {
            write_msg(&error(Value::Null, -32600, "invalid request"));
            continue;
        }
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        if method == "notifications/cancelled" {
            if let Some(rid) = msg.get("params").and_then(|p| p.get("requestId")) {
                let key = serde_json::to_string(rid).unwrap_or_default();
                if let Some(tok) = inflight.lock().unwrap().get(&key) {
                    tok.store(true, Ordering::Relaxed);
                }
            }
            continue;
        }
        if method == "tools/call" {
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            if id.is_null() {
                write_msg(&error(
                    Value::Null,
                    -32600,
                    "tools/call requires a non-null id",
                ));
                continue;
            }
            let key = serde_json::to_string(&id).unwrap_or_default();
            let token = Arc::new(AtomicBool::new(false));
            {
                let mut map = inflight.lock().unwrap();
                if map.len() >= MAX_INFLIGHT {
                    drop(map);
                    write_msg(&error(
                        id,
                        -32000,
                        &format!("server busy: {} tool calls already running", MAX_INFLIGHT),
                    ));
                    continue;
                }
                map.insert(key.clone(), token.clone());
            }
            let msg2 = msg.clone();
            let inflight2 = inflight.clone();
            let worker = thread::spawn(move || {
                CANCEL_FLAG.with(|c| *c.borrow_mut() = Some(token.clone()));
                let resp = handle(&msg2);
                CANCEL_FLAG.with(|c| *c.borrow_mut() = None);
                let cancelled = token.load(Ordering::Relaxed);
                inflight2.lock().unwrap().remove(&key);
                if !cancelled {
                    if let Some(r) = resp {
                        write_msg(&r);
                    }
                }
            });
            workers.push(worker);
            continue;
        }
        if let Some(r) = handle(&msg) {
            write_msg(&r)
        }
    }
    // stdin closed (or a read error): cancel every in-flight tool call and wait
    // briefly for the workers to clean up (run kills its job tree, watch cancels
    // I/O, fetch kills curl). A tool that ignores cancellation must not hang the
    // shutdown: after a short grace, exit anyway; Job objects use
    // KILL_ON_JOB_CLOSE so their child trees die with the process.
    {
        let map = inflight.lock().unwrap();
        for tok in map.values() {
            tok.store(true, Ordering::Relaxed);
        }
    }
    let grace = std::time::Instant::now() + std::time::Duration::from_millis(1000);
    while !workers.iter().all(|h| h.is_finished()) {
        if std::time::Instant::now() >= grace {
            std::process::exit(0);
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    for h in workers {
        let _ = h.join();
    }
    0
}

// --------------------------------------------------------------------------- //
// `ff call TOOL '{json}'` and `ff tools`
// --------------------------------------------------------------------------- //
pub fn cmd_call(a: &Args, cx: &mut Ctx) -> crate::util::CmdResult {
    let ajs = a.opt_str("args_json");
    let args: Value = match ajs {
        None => Value::Object(Map::new()),
        Some(s) => {
            if s.is_empty() {
                Value::Object(Map::new())
            } else {
                match serde_json::from_str(&s) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = writeln!(cx.err, "ff call: bad JSON: {}", e);
                        return Ok(1);
                    }
                }
            }
        }
    };
    let tool = a.str("tool");
    let (text, is_err, code) = call_tool(&tool, &args);
    if !text.is_empty() {
        let _ = writeln!(cx.out, "{}", text);
    }
    if is_err {
        Ok(1)
    } else {
        Ok(code)
    }
}

pub fn cmd_tools(a: &Args, cx: &mut Ctx) -> crate::util::CmdResult {
    let tools = tools_value();
    if a.flag("json") {
        let _ = writeln!(cx.out, "{}", py_json(&tools));
    } else if let Some(arr) = tools.as_array() {
        for t in arr {
            let _ = writeln!(
                cx.out,
                "{}\t{}",
                t.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                t.get("description").and_then(|v| v.as_str()).unwrap_or("")
            );
        }
    }
    Ok(0)
}
