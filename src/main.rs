#![allow(clippy::upper_case_acronyms)] // Win32 FFI type names mirror the Windows API
#![allow(clippy::type_complexity)] // boxed closures / render fn types
#![allow(clippy::chunks_exact_to_as_chunks)] // explicit 2-byte pairs are clearer here
#![allow(dead_code)] // Win32 FFI declarations and parity helpers are kept complete
#![allow(non_camel_case_types)] // WIN32_ERROR

// ffr — ff (fast file helper) in Rust. Full port of ff.py v2.2.
//
// Subcommands: ls stat du report big recent find grep read index diff query
//              watch usn mcp call tools
mod big;
mod du;
mod find;
mod fsops;
mod fsx;
mod grep;
mod index;
mod jobs;
mod ls;
mod mcp;
mod misc;
mod read;
mod recent;
mod report;
mod run;
mod update;
mod usn;
mod util;
mod watch;
mod winhost;
mod winreg;
mod winui;

use std::collections::HashMap;
use std::env;
use std::io;
use std::process::exit;

use util::{Args, CmdResult, Ctx, Val};

pub const VERSION: &str = "3.4.0-rust";

// --------------------------------------------------------------------------- //
// CLI spec + fast parser (mirrors ff.py's _SPECS / _parse_cli)
// --------------------------------------------------------------------------- //
#[derive(Clone, Copy)]
enum Kind {
    Flag,
    Int,
    Float,
    Str,
    Choice(&'static [&'static str]),
    Append,
}

#[derive(Clone)]
struct Opt {
    names: &'static [&'static str],
    dest: &'static str,
    kind: Kind,
    default: Option<Val>,
    required: bool,
}

#[derive(Clone, Copy)]
enum PosKind {
    One,
    Plus,
    Opt,
}

#[derive(Clone)]
struct Pos {
    name: &'static str,
    nargs: PosKind,
}

struct Spec {
    pos: Vec<Pos>,
    opts: Vec<Opt>,
}

fn flag(names: &'static [&'static str]) -> Opt {
    Opt {
        names,
        dest: "",
        kind: Kind::Flag,
        default: None,
        required: false,
    }
}
fn opt(names: &'static [&'static str], dest: &'static str, kind: Kind) -> Opt {
    Opt {
        names,
        dest,
        kind,
        default: None,
        required: false,
    }
}
fn opt_d(names: &'static [&'static str], dest: &'static str, kind: Kind, default: Val) -> Opt {
    Opt {
        names,
        dest,
        kind,
        default: Some(default),
        required: false,
    }
}
fn opt_req(names: &'static [&'static str], dest: &'static str) -> Opt {
    Opt {
        names,
        dest,
        kind: Kind::Str,
        default: None,
        required: true,
    }
}
fn p(name: &'static str, nargs: PosKind) -> Pos {
    Pos { name, nargs }
}

fn fmt_opts(o: &mut Vec<Opt>) {
    o.push(flag(&["--json"]));
    o.push(flag(&["--jsonl"]));
    o.push(flag(&["--tsv"]));
    o.push(opt(&["--fields"], "fields", Kind::Str));
}
fn scan_opts(o: &mut Vec<Opt>) {
    o.push(opt(&["--budget"], "budget", Kind::Float));
    o.push(opt(&["--state"], "state", Kind::Str));
}

fn spec_for(cmd: &str) -> Option<Spec> {
    let mut o: Vec<Opt> = Vec::new();
    let pos: Vec<Pos>;
    match cmd {
        "ls" => {
            pos = vec![p("path", PosKind::One)];
            o.push(flag(&["-l", "--long"]));
            o.push(opt_d(
                &["--sort"],
                "sort",
                Kind::Choice(&["name", "size", "time"]),
                Val::Str("name".into()),
            ));
            o.push(flag(&["-r", "--reverse"]));
            o.push(opt_d(&["--limit"], "limit", Kind::Int, Val::Int(0)));
            fmt_opts(&mut o);
        }
        "stat" => {
            pos = vec![p("paths", PosKind::Plus)];
            fmt_opts(&mut o);
        }
        "du" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt_d(&["-d", "--depth"], "depth", Kind::Int, Val::Int(0)));
            o.push(opt_d(&["--top"], "top", Kind::Int, Val::Int(30)));
            o.push(opt(&["--db"], "db", Kind::Str));
            scan_opts(&mut o);
            fmt_opts(&mut o);
        }
        "report" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt_d(&["--top"], "top", Kind::Int, Val::Int(20)));
            o.push(opt(&["--hours"], "hours", Kind::Float));
            o.push(opt(&["--depth"], "depth", Kind::Int));
            scan_opts(&mut o);
            fmt_opts(&mut o);
        }
        "big" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt_d(&["--top"], "top", Kind::Int, Val::Int(30)));
            o.push(opt(&["--hours"], "hours", Kind::Float));
            o.push(opt(&["--db"], "db", Kind::Str));
            scan_opts(&mut o);
            fmt_opts(&mut o);
        }
        "recent" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt_d(&["--hours"], "hours", Kind::Float, Val::Float(24.0)));
            o.push(opt(&["--since"], "since", Kind::Str));
            o.push(opt_d(
                &["--min-size"],
                "min_size",
                Kind::Float,
                Val::Float(0.0),
            ));
            o.push(opt_d(&["--top"], "top", Kind::Int, Val::Int(100)));
            o.push(opt(&["--db"], "db", Kind::Str));
            scan_opts(&mut o);
            fmt_opts(&mut o);
        }
        "find" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt(&["--name"], "name", Kind::Str));
            o.push(opt_d(
                &["--min-size"],
                "min_size",
                Kind::Float,
                Val::Float(0.0),
            ));
            o.push(opt_d(
                &["--max-size"],
                "max_size",
                Kind::Float,
                Val::Float(0.0),
            ));
            o.push(opt(&["--days"], "days", Kind::Float));
            o.push(opt(&["--type"], "ftype", Kind::Choice(&["f", "d"])));
            o.push(opt_d(&["--limit"], "limit", Kind::Int, Val::Int(200)));
            o.push(flag(&["--detail"]));
            o.push(opt(&["--db"], "db", Kind::Str));
            scan_opts(&mut o);
            fmt_opts(&mut o);
        }
        "grep" => {
            pos = vec![p("pattern", PosKind::One), p("paths", PosKind::Plus)];
            o.push(flag(&["-i", "--ignore-case"]));
            o.push(opt_d(&["--max"], "max", Kind::Int, Val::Int(0)));
            o.push(flag(&["-l", "--files-only"]));
            o.push(flag(&["-a", "--binary"]));
            o.push(opt_d(
                &["--max-file-size"],
                "max_file_size",
                Kind::Float,
                Val::Float(64.0),
            ));
            fmt_opts(&mut o);
        }
        "read" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt(&["--head"], "head", Kind::Int));
            o.push(opt(&["--tail"], "tail", Kind::Int));
            o.push(opt(&["--start"], "start", Kind::Int));
            o.push(opt(&["--lines"], "lines", Kind::Int));
            o.push(flag(&["-n", "--number"]));
            o.push(flag(&["--all"]));
        }
        "index" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt_req(&["--db"], "db"));
            o.push(opt(&["--exclude"], "exclude", Kind::Append));
            o.push(flag(&["--quiet"]));
            fmt_opts(&mut o);
        }
        "diff" => {
            pos = vec![p("old", PosKind::One), p("new", PosKind::One)];
            o.push(opt_d(&["--top"], "top", Kind::Int, Val::Int(50)));
            fmt_opts(&mut o);
        }
        "query" => {
            pos = vec![p("db", PosKind::One), p("sql", PosKind::One)];
            o.push(opt_d(&["--limit"], "limit", Kind::Int, Val::Int(1000)));
            o.push(opt_d(
                &["--timeout"],
                "timeout",
                Kind::Float,
                Val::Float(30.0),
            ));
            fmt_opts(&mut o);
        }
        "watch" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt_d(
                &["--seconds"],
                "seconds",
                Kind::Float,
                Val::Float(30.0),
            ));
            o.push(opt_d(&["--top"], "top", Kind::Int, Val::Int(30)));
            o.push(opt_d(&["--min-delta"], "min_delta", Kind::Int, Val::Int(0)));
            fmt_opts(&mut o);
        }
        "usn" => {
            pos = vec![];
            o.push(opt_d(
                &["--drive"],
                "drive",
                Kind::Str,
                Val::Str("C".into()),
            ));
            o.push(opt_req(&["--since"], "since"));
            o.push(flag(&["--no-paths"]));
            o.push(opt_d(&["--top"], "top", Kind::Int, Val::Int(500)));
            fmt_opts(&mut o);
        }
        "run" => {
            pos = vec![p("cmd", PosKind::Plus)];
            o.push(opt_d(
                &["--shell"],
                "shell",
                Kind::Choice(&["none", "sh", "bash", "cmd", "ps", "pwsh"]),
                Val::Str("none".into()),
            ));
            o.push(opt(&["-C", "--cwd"], "cwd", Kind::Str));
            o.push(opt(&["--timeout"], "timeout", Kind::Float));
            o.push(opt(&["--stdin"], "stdin", Kind::Str));
            o.push(opt(&["--stdin-file"], "stdin_file", Kind::Str));
            o.push(opt(&["--env"], "env", Kind::Append));
            o.push(opt_d(
                &["--max-bytes"],
                "max_bytes",
                Kind::Int,
                Val::Int(196608),
            ));
            o.push(flag(&["--elevate"]));
            fmt_opts(&mut o);
        }
        "write" => {
            pos = vec![p("path", PosKind::One)];
            o.push(opt(&["--text"], "text", Kind::Str));
            o.push(flag(&["--stdin"]));
            o.push(opt(&["--stdin-file"], "stdin_file", Kind::Str));
            o.push(flag(&["--append"]));
            o.push(flag(&["--mkdirs"]));
            o.push(opt(&["--old"], "old", Kind::Str));
            o.push(opt(&["--new"], "new", Kind::Str));
            o.push(flag(&["--all"]));
            o.push(flag(&["--dry-run"]));
            fmt_opts(&mut o);
        }
        "cp" => {
            pos = vec![p("paths", PosKind::Plus)];
            o.push(flag(&["-r", "--recursive"]));
            o.push(flag(&["--dry-run"]));
            fmt_opts(&mut o);
        }
        "mv" => {
            pos = vec![p("paths", PosKind::Plus)];
            o.push(flag(&["--force"]));
            o.push(flag(&["--dry-run"]));
            fmt_opts(&mut o);
        }
        "rm" => {
            pos = vec![p("paths", PosKind::Plus)];
            o.push(flag(&["-r", "--recursive"]));
            o.push(flag(&["--trash"]));
            o.push(flag(&["--dry-run"]));
            fmt_opts(&mut o);
        }
        "mkdir" => {
            pos = vec![p("paths", PosKind::Plus)];
            o.push(flag(&["-p", "--parents"]));
            o.push(flag(&["--dry-run"]));
            fmt_opts(&mut o);
        }
        "touch" => {
            pos = vec![p("paths", PosKind::Plus)];
            fmt_opts(&mut o);
        }
        "reg" => {
            pos = vec![p("key", PosKind::One)];
            o.push(opt(&["--value"], "value", Kind::Str));
            o.push(opt_d(&["--max"], "max", Kind::Int, Val::Int(500)));
            fmt_opts(&mut o);
        }
        "eventlog" => {
            pos = vec![];
            o.push(opt_d(
                &["--log"],
                "log",
                Kind::Str,
                Val::Str("Application".into()),
            ));
            o.push(opt_d(&["--max"], "max", Kind::Int, Val::Int(50)));
            o.push(opt(&["--level"], "level", Kind::Int));
            o.push(opt(&["--event-id"], "event_id", Kind::Int));
            o.push(opt(&["--since"], "since", Kind::Str));
            o.push(flag(&["--messages"]));
            fmt_opts(&mut o);
        }
        "svc" => {
            pos = vec![];
            o.push(opt(&["--filter"], "filter", Kind::Str));
            o.push(opt(&["--state"], "state", Kind::Str));
            o.push(flag(&["--running"]));
            o.push(flag(&["--full"]));
            o.push(flag(&["--startup"]));
            fmt_opts(&mut o);
        }
        "net" => {
            pos = vec![];
            o.push(flag(&["--listen"]));
            o.push(opt(&["--pid"], "pid", Kind::Int));
            fmt_opts(&mut o);
        }
        "sysinfo" => {
            pos = vec![];
            fmt_opts(&mut o);
        }
        "handles" => {
            pos = vec![p("path", PosKind::One)];
            fmt_opts(&mut o);
        }
        "windows" => {
            pos = vec![];
            o.push(flag(&["--all"]));
            o.push(opt(&["--filter"], "filter", Kind::Str));
            fmt_opts(&mut o);
        }
        "clip" => {
            pos = vec![];
            o.push(opt(&["--set"], "set", Kind::Str));
            o.push(opt(&["--set-file"], "set_file", Kind::Str));
            fmt_opts(&mut o);
        }
        "screen" => {
            pos = vec![];
            o.push(opt(&["--out"], "out", Kind::Str));
            fmt_opts(&mut o);
        }
        "schedule" => {
            pos = vec![p("action", PosKind::One), p("name", PosKind::Opt)];
            o.push(opt(&["--at"], "at", Kind::Str));
            o.push(opt(&["--date"], "date", Kind::Str));
            o.push(flag(&["--daily"]));
            o.push(opt(&["--cmd"], "cmd", Kind::Str));
            fmt_opts(&mut o);
        }
        "open" => {
            pos = vec![p("target", PosKind::One)];
            fmt_opts(&mut o);
        }
        "fetch" => {
            pos = vec![p("url", PosKind::One)];
            o.push(opt(&["--out"], "out", Kind::Str));
            o.push(opt_d(
                &["--timeout"],
                "timeout",
                Kind::Float,
                Val::Float(30.0),
            ));
            o.push(opt(&["--header"], "header", Kind::Append));
            fmt_opts(&mut o);
        }
        "job" => {
            pos = vec![];
            fmt_opts(&mut o);
        }
        "restart" => {
            pos = vec![p("name", PosKind::Opt)];
            o.push(opt(&["--pid"], "pid", Kind::Int));
            o.push(opt_d(&["--wait"], "wait", Kind::Float, Val::Float(2.0)));
            o.push(flag(&["--no-relaunch"]));
            o.push(flag(&["--dry-run"]));
            o.push(flag(&["--json"]));
        }
        "update" => {
            pos = vec![];
            o.push(flag(&["--check"]));
            o.push(flag(&["--status"]));
            o.push(opt(&["--auto"], "auto", Kind::Choice(&["on", "off"])));
            o.push(flag(&["--force"]));
            o.push(flag(&["--sigstore", "--require-sigstore"]));
            o.push(opt(&["--base"], "base", Kind::Str));
            o.push(opt_d(
                &["--timeout"],
                "timeout",
                Kind::Float,
                Val::Float(15.0),
            ));
            fmt_opts(&mut o);
        }
        "call" => {
            pos = vec![p("tool", PosKind::One), p("args_json", PosKind::Opt)];
        }
        "tools" => {
            pos = vec![];
            o.push(flag(&["--json"]));
        }
        _ => return None,
    }
    Some(Spec { pos, opts: o })
}

fn derive_dest(names: &[&'static str]) -> String {
    let nm = names
        .iter()
        .find(|n| n.starts_with("--"))
        .unwrap_or(&names[0]);
    nm.trim_start_matches('-').replace('-', "_")
}

fn put_val(a: &mut Args, opt: &Opt, dest: &str, dname: &str, s: &str) -> Result<(), String> {
    match opt.kind {
        Kind::Int => match s.trim().parse::<i64>() {
            Ok(v) => {
                a.put(dest, Val::Int(v));
                Ok(())
            }
            Err(_) => Err(format!("argument {}: invalid int value: '{}'", dname, s)),
        },
        Kind::Float => match s.trim().parse::<f64>() {
            Ok(v) => {
                a.put(dest, Val::Float(v));
                Ok(())
            }
            Err(_) => Err(format!("argument {}: invalid float value: '{}'", dname, s)),
        },
        Kind::Choice(ch) => {
            if !ch.contains(&s) {
                let list: Vec<String> = ch.iter().map(|c| format!("'{}'", c)).collect();
                return Err(format!(
                    "argument {}: invalid choice: '{}' (choose from {})",
                    dname,
                    s,
                    list.join(", ")
                ));
            }
            a.put(dest, Val::Str(s.to_string()));
            Ok(())
        }
        Kind::Append => {
            let mut l = match a.v.get(dest) {
                Some(Val::List(l)) => l.clone(),
                _ => Vec::new(),
            };
            l.push(s.to_string());
            a.put(dest, Val::List(l));
            Ok(())
        }
        _ => {
            a.put(dest, Val::Str(s.to_string()));
            Ok(())
        }
    }
}

fn parse_cli(cmd: &str, argv: &[String]) -> Result<Args, String> {
    let spec = spec_for(cmd).unwrap();
    let mut a = Args::new(cmd);
    let nopts = spec.opts.len();
    let mut dests: Vec<String> = vec![String::new(); nopts];
    let mut long_map: HashMap<String, usize> = HashMap::new();
    let mut short_map: HashMap<char, usize> = HashMap::new();
    let mut required: Vec<(String, usize)> = Vec::new();
    for (idx, opt) in spec.opts.iter().enumerate() {
        let dest = if opt.dest.is_empty() {
            derive_dest(opt.names)
        } else {
            opt.dest.to_string()
        };
        if let Some(d) = &opt.default {
            a.put(&dest, d.clone());
        }
        if opt.required {
            required.push((opt.names[0].to_string(), idx));
        }
        for nm in opt.names {
            if nm.starts_with("--") {
                long_map.insert(nm.to_string(), idx);
            } else {
                short_map.insert(nm.chars().nth(1).unwrap(), idx);
            }
        }
        dests[idx] = dest;
    }

    let mut pos: Vec<String> = Vec::new();
    let mut end_opts = false;
    let mut i = 0usize;
    while i < argv.len() {
        let t = argv[i].as_str();
        i += 1;
        if end_opts
            || t == "-"
            || !t.starts_with('-')
            || t.len() == 1
            || t.as_bytes()[1].is_ascii_digit()
        {
            pos.push(t.to_string());
            continue;
        }
        if t == "--" {
            end_opts = true;
            continue;
        }
        if t.starts_with("--") {
            let (name, iv): (String, Option<String>) = match t.find('=') {
                Some(k) => (t[..k].to_string(), Some(t[k + 1..].to_string())),
                None => (t.to_string(), None),
            };
            let idx = if let Some(&ix) = long_map.get(&name) {
                ix
            } else {
                let cands: Vec<&String> =
                    long_map.keys().filter(|k| k.starts_with(&name)).collect();
                if cands.len() == 1 {
                    long_map[cands[0]]
                } else {
                    return Err(format!("unrecognized arguments: {}", t));
                }
            };
            let opt = &spec.opts[idx];
            let dest = &dests[idx];
            if matches!(opt.kind, Kind::Flag) {
                if let Some(iv) = iv {
                    return Err(format!(
                        "argument {}: ignored explicit argument '{}'",
                        name, iv
                    ));
                }
                a.put(dest, Val::Bool(true));
            } else {
                let val = match iv {
                    Some(v) => v,
                    None => {
                        if i >= argv.len() {
                            return Err(format!("argument {}: expected one argument", name));
                        }
                        let v = argv[i].clone();
                        i += 1;
                        v
                    }
                };
                put_val(&mut a, opt, dest, &name, &val)?;
            }
        } else {
            let chars: Vec<char> = t.chars().collect();
            let mut j = 1usize;
            while j < chars.len() {
                let ch = chars[j];
                let idx = match short_map.get(&ch) {
                    Some(&ix) => ix,
                    None => return Err(format!("unrecognized arguments: {}", t)),
                };
                let opt = &spec.opts[idx];
                let dest = &dests[idx];
                if matches!(opt.kind, Kind::Flag) {
                    a.put(dest, Val::Bool(true));
                    j += 1;
                } else {
                    let mut rest: String = chars[j + 1..].iter().collect();
                    if rest.starts_with('=') {
                        rest = rest[1..].to_string();
                    }
                    if rest.is_empty() {
                        if i >= argv.len() {
                            return Err(format!("argument -{}: expected one argument", ch));
                        }
                        rest = argv[i].clone();
                        i += 1;
                    }
                    put_val(&mut a, opt, dest, &format!("-{}", ch), &rest)?;
                    j = chars.len();
                }
            }
        }
    }

    let mut pi = 0usize;
    let mut missing: Vec<String> = Vec::new();
    for ps in &spec.pos {
        match ps.nargs {
            PosKind::One => {
                if pi < pos.len() {
                    a.put_str(ps.name, &pos[pi]);
                    pi += 1;
                } else {
                    missing.push(ps.name.to_string());
                }
            }
            PosKind::Plus => {
                if pi < pos.len() {
                    let l: Vec<String> = pos[pi..].to_vec();
                    a.put_list(ps.name, &l);
                    pi = pos.len();
                } else {
                    missing.push(ps.name.to_string());
                }
            }
            PosKind::Opt => {
                if pi < pos.len() {
                    a.put_str(ps.name, &pos[pi]);
                    pi += 1;
                }
            }
        }
    }
    for (nm, idx) in &required {
        if !a.v.contains_key(&dests[*idx]) {
            missing.push(nm.clone());
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "the following arguments are required: {}",
            missing.join(", ")
        ));
    }
    if pi < pos.len() {
        return Err(format!("unrecognized arguments: {}", pos[pi..].join(" ")));
    }
    Ok(a)
}

// --------------------------------------------------------------------------- //
// dispatch
// --------------------------------------------------------------------------- //
pub fn dispatch(cmd: &str, a: &Args, cx: &mut Ctx) -> CmdResult {
    match cmd {
        "ls" => ls::cmd_ls(a, cx),
        "stat" => ls::cmd_stat(a, cx),
        "du" => du::cmd_du(a, cx),
        "report" => report::cmd_report(a, cx),
        "big" => big::cmd_big(a, cx),
        "recent" => recent::cmd_recent(a, cx),
        "find" => find::cmd_find(a, cx),
        "grep" => grep::cmd_grep(a, cx),
        "read" => read::cmd_read(a, cx),
        "index" => index::cmd_index(a, cx),
        "diff" => index::cmd_diff(a, cx),
        "query" => index::cmd_query(a, cx),
        "watch" => watch::cmd_watch(a, cx),
        "usn" => usn::cmd_usn(a, cx),
        "run" => run::cmd_run(a, cx),
        "write" => fsx::cmd_write(a, cx),
        "cp" => fsx::cmd_cp(a, cx),
        "mv" => fsx::cmd_mv(a, cx),
        "rm" => fsx::cmd_rm(a, cx),
        "mkdir" => fsx::cmd_mkdir(a, cx),
        "touch" => fsx::cmd_touch(a, cx),
        "reg" => winreg::cmd_reg(a, cx),
        "eventlog" => winhost::cmd_eventlog(a, cx),
        "svc" => winhost::cmd_svc(a, cx),
        "net" => winhost::cmd_net(a, cx),
        "sysinfo" => winhost::cmd_sysinfo(a, cx),
        "handles" => winhost::cmd_handles(a, cx),
        "windows" => winui::cmd_windows(a, cx),
        "clip" => winui::cmd_clip(a, cx),
        "screen" => winui::cmd_screen(a, cx),
        "schedule" => misc::cmd_schedule(a, cx),
        "open" => misc::cmd_open(a, cx),
        "fetch" => misc::cmd_fetch(a, cx),
        "job" => jobs::cmd_job(a, cx),
        "restart" => winhost::cmd_restart(a, cx),
        "update" => update::cmd_update(a, cx),
        "call" => mcp::cmd_call(a, cx),
        "tools" => mcp::cmd_tools(a, cx),
        other => Err(format!("ff: unknown command: {}", other)),
    }
}

fn print_help(cmd: &str) {
    if let Some(spec) = spec_for(cmd) {
        let mut names: Vec<String> = Vec::new();
        for ps in &spec.pos {
            match ps.nargs {
                PosKind::One => names.push(ps.name.to_string()),
                PosKind::Plus => names.push(format!("{}...", ps.name)),
                PosKind::Opt => names.push(format!("[{}]", ps.name)),
            }
        }
        println!("usage: ff {} {}", cmd, names.join(" "));
        for opt in &spec.opts {
            println!("  {}", opt.names.join(", "));
        }
    } else {
        println!("ff {} — fast file helper for AI agents", VERSION);
        println!("usage: ff <command> [options]");
        println!("commands:");
        println!("  ls stat du report big recent find grep read index diff query watch usn mcp call tools");
        println!("  run write cp mv rm mkdir touch reg eventlog svc net sysinfo handles windows clip screen schedule open fetch job restart update");
        println!("run `ff <command> --help` for details");
    }
}

fn main() {
    let argv: Vec<String> = env::args().skip(1).collect();
    if argv.is_empty() {
        eprintln!("usage: ff <command> [args]");
        exit(2);
    }
    if argv[0] == "mcp" {
        exit(mcp::run_mcp_server());
    }
    if argv[0] == "--version" || argv[0] == "-V" {
        println!("ff {}", VERSION);
        exit(0);
    }
    if argv[0] == "-h" || argv[0] == "--help" || argv[0] == "help" {
        print_help("");
        exit(0);
    }
    if argv[0] == "job" {
        exit(jobs::cli_main(&argv[1..]));
    }
    if argv[0] == "__relaunch" {
        exit(winhost::relaunch_helper(&argv[1..]));
    }
    if argv[0] == "__elevrun" {
        exit(run::elev_helper(&argv[1..]));
    }
    let cmd = argv[0].as_str();
    let wants_help = argv[1..].iter().any(|x| x == "-h" || x == "--help");
    if spec_for(cmd).is_none() {
        if wants_help {
            print_help(cmd);
            exit(0);
        }
        eprintln!("ff: error: invalid choice: '{}' (choose from 'ls', 'stat', 'du', 'report', 'big', 'recent', 'find', 'grep', 'read', 'index', 'diff', 'query', 'watch', 'usn', 'mcp', 'call', 'tools', 'run', 'write', 'cp', 'mv', 'rm', 'mkdir', 'touch', 'reg', 'eventlog', 'svc', 'net', 'sysinfo', 'handles', 'windows', 'clip', 'screen', 'schedule', 'open', 'fetch', 'job', 'restart', 'update')", cmd);
        exit(2);
    }
    if wants_help {
        print_help(cmd);
        exit(0);
    }
    let a = match parse_cli(cmd, &argv[1..]) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ff {}: error: {}", cmd, e);
            exit(2);
        }
    };
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut err = io::stderr();
    let mut cx = Ctx {
        out: &mut out,
        err: &mut err,
    };
    let code = match dispatch(cmd, &a, &mut cx) {
        Ok(c) => c,
        Err(msg) => {
            let _ = writeln!(cx.err, "{}", msg);
            1
        }
    };
    let _ = cx.out.flush();
    exit(code);
}
