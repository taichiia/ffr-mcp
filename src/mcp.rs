// mcp.rs — MCP stdio server (JSON-RPC), call TOOL, tools; tool argument conversion.
use std::io::{self, BufRead, BufReader, Write};

use serde_json::{Map, Value};

use crate::util::{obj, py_json, Args, Ctx, Val};
use crate::VERSION;

const TOOLS_JSON: &str = include_str!("mcp_tools.json");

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
    Ok(a)
}

fn conv_watch(d: &Value) -> Result<Args, String> {
    let d = d.as_object().cloned().unwrap_or_default();
    let mut a = Args::new("watch");
    a.put_str("path", &req_str(&d, "path")?);
    let secs = match d.get("seconds") {
        None => 30.0,
        Some(v) => {
            if truthy(v) {
                jfloat(v)?
            } else {
                30.0
            }
        }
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
    let mut results: Vec<Value> = Vec::with_capacity(calls.len());
    let mut any_err = false;
    for c in &calls {
        let tool = c.get("tool").and_then(|v| v.as_str()).unwrap_or("");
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
        results.push(obj(vec![
            ("tool", Value::String(tool.to_string())),
            ("ok", Value::Bool(!is_err)),
            ("code", Value::Number(code.into())),
            ("text", Value::String(text)),
        ]));
    }
    let v = obj(vec![("results", Value::Array(results))]);
    (py_json(&v), any_err, if any_err { 1 } else { 0 })
}

// --------------------------------------------------------------------------- //
// mcp_call
// --------------------------------------------------------------------------- //
pub fn call_tool(name: &str, arguments: &Value) -> (String, bool, i32) {
    if name == "batch" {
        return batch_tool(arguments);
    }
    // The MCP stdio channel IS stdin: a tool that reads host stdin would swallow the
    // JSON-RPC stream and deadlock the whole server. Reject in MCP mode (CLI keeps stdin).
    if name == "write" {
        if arguments.get("stdin").map(truthy).unwrap_or(false) {
            return (
                "bad arguments for write: stdin=true is not available over MCP (stdin is the JSON-RPC channel); use text=... or stdin_file=PATH".to_string(),
                true,
                1,
            );
        }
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
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let mut cx = Ctx {
        out: &mut out,
        err: &mut err,
    };
    match crate::dispatch(name, &a, &mut cx) {
        Ok(code) => {
            let o = String::from_utf8_lossy(&out).into_owned();
            let e = String::from_utf8_lossy(&err).into_owned();
            let mut text = o.trim_end_matches('\n').to_string();
            let errs = e.trim_matches('\n').to_string();
            if !errs.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&errs);
            }
            (text, false, code)
        }
        Err(msg) => {
            let o = String::from_utf8_lossy(&out).into_owned();
            let e = String::from_utf8_lossy(&err).into_owned();
            let text = format!("{}{}{}", o, e, msg).trim().to_string();
            (text, true, 1)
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
                    Value::String("Fast file-system helper. Prefer report for a one-pass overview; use index+diff for snapshots and change tracking; pass budget+state for very large trees. Host-side tools act outside the Claude sandbox: run (execute a process and capture output), write/cp/mv/rm/mkdir/touch, reg, eventlog, svc, net, sysinfo, handles, windows, clip, screen, schedule, open, fetch, job (background), batch (several calls in one round trip), restart (kill+relaunch a host app by name, e.g. claude/codex).".into()),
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

fn write_msg(out: &mut dyn Write, v: &Value) {
    let _ = writeln!(out, "{}", py_json(v));
    let _ = out.flush();
}

pub fn run_mcp_server() -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut out = stdout.lock();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let s = String::from_utf8_lossy(&buf);
        let t = s.trim();
        if t.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(t) {
            Ok(v) => v,
            Err(_) => {
                write_msg(&mut out, &error(Value::Null, -32700, "parse error"));
                continue;
            }
        };
        if let Value::Array(arr) = msg {
            let mut outs: Vec<Value> = Vec::new();
            for m in &arr {
                if m.is_object() {
                    if let Some(r) = handle(m) {
                        outs.push(r);
                    }
                } else {
                    outs.push(error(Value::Null, -32600, "invalid request"));
                }
            }
            if !outs.is_empty() {
                write_msg(&mut out, &Value::Array(outs));
            }
            continue;
        }
        if !msg.is_object() {
            write_msg(&mut out, &error(Value::Null, -32600, "invalid request"));
            continue;
        }
        match handle(&msg) {
            Some(r) => write_msg(&mut out, &r),
            None => {}
        }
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
