// jobs.rs — ff job: background host jobs (start / list / stop / logs / clean).
// Jobs live in <temp>/ffjobs/<id>/{meta.json,out.txt,err.txt} and survive the caller.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::util::{jnum_u, obj, py_json, vs_owned, Args, CmdResult, Ctx};

fn jobs_dir() -> PathBuf {
    std::env::temp_dir().join("ffjobs")
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn read_meta(dir: &Path) -> Option<Value> {
    let s = fs::read_to_string(dir.join("meta.json")).ok()?;
    serde_json::from_str(&s).ok()
}

// Windows helpers: process creation time (FILETIME as u64) guards against PID reuse.
#[cfg(windows)]
fn win_open(pid: u32, access: u32) -> *mut std::ffi::c_void {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    }
    unsafe { OpenProcess(access, 0, pid) }
}

#[cfg(windows)]
fn win_proc_info(pid: u32) -> Option<(u64, u32)> {
    // (creation FILETIME as u64, exit code); None if the process cannot be opened
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetProcessTimes(
            h: *mut c_void,
            ct: *mut [u32; 2],
            et: *mut [u32; 2],
            kt: *mut [u32; 2],
            ut: *mut [u32; 2],
        ) -> i32;
        fn GetExitCodeProcess(h: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }
    unsafe {
        let h = win_open(pid, 0x1000 /*QUERY_LIMITED_INFORMATION*/);
        if h.is_null() {
            return None;
        }
        let mut ct = [0u32; 2];
        let mut et = [0u32; 2];
        let mut kt = [0u32; 2];
        let mut ut = [0u32; 2];
        let mut code: u32 = 0;
        let ok1 = GetProcessTimes(h, &mut ct, &mut et, &mut kt, &mut ut);
        let ok2 = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        if ok1 == 0 || ok2 == 0 {
            return None;
        }
        Some((((ct[1] as u64) << 32) | ct[0] as u64, code))
    }
}

#[cfg(windows)]
fn proc_creation(pid: u32) -> u64 {
    win_proc_info(pid).map(|(c, _)| c).unwrap_or(0)
}
#[cfg(not(windows))]
fn proc_creation(_pid: u32) -> u64 {
    0
}

fn pid_alive(pid: u32, created: Option<u64>) -> bool {
    #[cfg(unix)]
    {
        let _ = created;
        std::path::Path::new(&format!("/proc/{}", pid)).exists()
    }
    #[cfg(windows)]
    {
        // Refuse to report/kill a PID when the recorded creation time is missing:
        // without it a reused PID could be mistaken for the job.
        let Some(want) = created.filter(|c| *c != 0) else {
            return false;
        };
        match win_proc_info(pid) {
            Some((ct, code)) => code == 259 /*STILL_ACTIVE*/ && ct == want,
            None => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, created);
        true
    }
}

#[cfg(windows)]
fn snapshot_procs() -> Vec<(u32, u32, u64)> {
    use std::ffi::c_void;
    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Process32FirstW(snap: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snap: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(0x2 /*TH32CS_SNAPPROCESS*/, 0);
        if snap.is_null() || snap == (-1isize as *mut c_void) {
            return out;
        }
        let mut e: ProcessEntry32W = std::mem::zeroed();
        e.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        if Process32FirstW(snap, &mut e) != 0 {
            loop {
                let c = proc_creation(e.th32_process_id);
                out.push((e.th32_process_id, e.th32_parent_process_id, c));
                if Process32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

fn kill_pid(pid: u32, created: Option<u64>) -> bool {
    #[cfg(unix)]
    {
        let _ = created;
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        unsafe {
            // job start creates a new process group; signal the whole group first.
            if kill(-(pid as i32), 15) == 0 {
                return true;
            }
            kill(pid as i32, 15) == 0
        }
    }
    #[cfg(windows)]
    {
        use std::collections::{HashMap, VecDeque};
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        extern "system" {
            fn TerminateProcess(h: *mut c_void, code: u32) -> i32;
            fn GetProcessTimes(
                h: *mut c_void,
                ct: *mut [u32; 2],
                et: *mut [u32; 2],
                kt: *mut [u32; 2],
                ut: *mut [u32; 2],
            ) -> i32;
            fn CloseHandle(h: *mut c_void) -> i32;
        }
        let Some(c) = created.filter(|c| *c != 0) else {
            return false;
        };
        unsafe {
            // one handle: verify creation time then terminate — avoids PID-reuse races (TOCTOU)
            let h = win_open(
                pid,
                0x0001 /*TERMINATE*/ | 0x1000, /*QUERY_LIMITED_INFORMATION*/
            );
            if h.is_null() {
                return false;
            }
            let mut ct = [0u32; 2];
            let mut et = [0u32; 2];
            let mut kt = [0u32; 2];
            let mut ut = [0u32; 2];
            let ok = GetProcessTimes(h, &mut ct, &mut et, &mut kt, &mut ut);
            let cur = ((ct[1] as u64) << 32) | ct[0] as u64;
            if ok == 0 || cur != c {
                // Never skip the creation-time check when GetProcessTimes fails.
                CloseHandle(h);
                return false;
            }
            // Snapshot the process tree and open/verify every descendant handle
            // before killing the root, so children cannot be missed or PID-reused.
            let procs = snapshot_procs();
            let mut children: HashMap<u32, Vec<(u32, u64)>> = HashMap::new();
            for (cp, pp, cc) in &procs {
                children.entry(*pp).or_default().push((*cp, *cc));
            }
            let mut queue: VecDeque<u32> = VecDeque::new();
            queue.push_back(pid);
            let mut desc: Vec<(*mut c_void, u32)> = Vec::new();
            let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
            seen.insert(pid);
            while let Some(cur_pid) = queue.pop_front() {
                if let Some(kids) = children.get(&cur_pid) {
                    for &(kp, kc) in kids {
                        if !seen.insert(kp) {
                            continue;
                        }
                        queue.push_back(kp);
                        let kh = win_open(kp, 0x0001 /*TERMINATE*/ | 0x1000);
                        if kh.is_null() {
                            continue;
                        }
                        let mut kct = [0u32; 2];
                        let mut ket = [0u32; 2];
                        let mut kkt = [0u32; 2];
                        let mut kut = [0u32; 2];
                        let gok = GetProcessTimes(kh, &mut kct, &mut ket, &mut kkt, &mut kut);
                        let kcur = ((kct[1] as u64) << 32) | kct[0] as u64;
                        if gok == 0 || kc == 0 || kcur != kc {
                            CloseHandle(kh);
                            continue;
                        }
                        desc.push((kh, kp));
                    }
                }
            }
            // Terminate root first (stops new children), then every verified descendant.
            let ok = TerminateProcess(h, 1);
            for (kh, _) in &desc {
                TerminateProcess(*kh, 1);
                CloseHandle(*kh);
            }
            CloseHandle(h);
            ok != 0
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, created);
        false
    }
}

fn list_jobs() -> Vec<(String, PathBuf, Value, bool)> {
    let jd = jobs_dir();
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(&jd) {
        for e in rd.flatten() {
            let dir = e.path();
            if !dir.is_dir() {
                continue;
            }
            if let Some(m) = read_meta(&dir) {
                let pid = m.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                let created = m.get("created").and_then(|v| v.as_u64());
                let alive = pid != 0 && pid_alive(pid, created);
                let id = m
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                out.push((id, dir, m, alive));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub fn cmd_job(a: &Args, cx: &mut Ctx) -> CmdResult {
    let action = a.str("action");
    let json = a.flag("json");
    match action.as_str() {
        "start" => job_start(a, cx, json),
        "list" => job_list(cx, json),
        "stop" => job_stop(a, cx, json),
        "logs" => job_logs(a, cx),
        "clean" => job_clean(cx, json),
        other => Err(format!(
            "ff job: unknown action '{}' (start|list|stop|logs|clean)",
            other
        )),
    }
}

fn validate_job_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(format!(
            "ff job: invalid job id '{}' (allowed: letters, digits, '_', '-')",
            id
        ));
    }
    Ok(())
}

fn job_start(a: &Args, cx: &mut Ctx, json: bool) -> CmdResult {
    use std::sync::atomic::{AtomicU64, Ordering};
    static JOB_SEQ: AtomicU64 = AtomicU64::new(0);
    let toks = a.list("cmd");
    if toks.is_empty() {
        return Err("ff job start: missing command".to_string());
    }
    let name = a.opt_str("name").unwrap_or_default();
    let cwd = a.opt_str("cwd");
    let shell = a.opt_str("shell").unwrap_or_default();
    let jd = jobs_dir();
    fs::create_dir_all(&jd).map_err(|e| format!("ff job: {}", e))?;
    let pid_self = std::process::id();
    let (id, dir) = loop {
        let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand_id = format!("j{}-{}-{}", now_ms(), pid_self, seq);
        let cand_dir = jd.join(&cand_id);
        match fs::create_dir(&cand_dir) {
            Ok(()) => break (cand_id, cand_dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("ff job: {}", e)),
        }
    };
    let out_f = dir.join("out.txt");
    let err_f = dir.join("err.txt");
    let fo = fs::File::create(&out_f).map_err(|e| format!("ff job: {}", e))?;
    let fe = fs::File::create(&err_f).map_err(|e| format!("ff job: {}", e))?;
    let cmdline = toks.join(" ");
    let mut cmd = crate::run::build_command(&shell, &toks, cwd.as_deref(), &[])?;
    cmd.stdin(std::process::Stdio::null()).stdout(fo).stderr(fe);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("ff job: cannot start: {}", e))?;
    let pid = child.id();
    let created = proc_creation(pid);
    let meta = obj(vec![
        ("id", vs_owned(id.clone())),
        ("name", vs_owned(name.clone())),
        ("pid", jnum_u(pid as u64)),
        ("created", jnum_u(created)),
        ("started", jnum_u(now_ms() as u64)),
        ("cwd", vs_owned(cwd.clone().unwrap_or_default())),
        ("shell", vs_owned(shell.clone())),
        ("cmd", vs_owned(cmdline.clone())),
    ]);
    let _ = fs::write(dir.join("meta.json"), py_json(&meta));
    if json {
        let _ = writeln!(cx.out, "{}", py_json(&meta));
    } else {
        let _ = writeln!(
            cx.out,
            "started {} pid={} {}",
            id,
            pid,
            if name.is_empty() {
                cmdline.as_str()
            } else {
                name.as_str()
            }
        );
    }
    Ok(0)
}

fn job_list(cx: &mut Ctx, json: bool) -> CmdResult {
    let jobs = list_jobs();
    if json {
        let arr: Vec<Value> = jobs
            .iter()
            .map(|(_, _, m, alive)| {
                let mut v = m.clone();
                if let Value::Object(o) = &mut v {
                    o.insert("alive".into(), Value::Bool(*alive));
                }
                v
            })
            .collect();
        let _ = writeln!(cx.out, "{}", py_json(&Value::Array(arr)));
    } else {
        let _ = writeln!(cx.out, "id\tpid\talive\tname\tcmd");
        for (id, _, m, alive) in &jobs {
            let _ = writeln!(
                cx.out,
                "{}\t{}\t{}\t{}\t{}",
                id,
                m.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                if *alive { "alive" } else { "done" },
                m.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                m.get("cmd").and_then(|v| v.as_str()).unwrap_or("")
            );
        }
    }
    Ok(0)
}

fn find_job(id: &str) -> Result<(PathBuf, Value), String> {
    validate_job_id(id)?;
    let exact = jobs_dir().join(id);
    let dir = if exact.is_dir() {
        exact
    } else {
        // allow unambiguous id prefix (e.g. `j12` matches `j1234567890123`)
        let mut hits: Vec<PathBuf> = std::fs::read_dir(jobs_dir())
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_dir()
                            && p.file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| n != id && n.starts_with(id))
                                .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default();
        hits.sort();
        match hits.len() {
            1 => hits.pop().unwrap(),
            0 => return Err(format!("ff job: no such job '{}'", id)),
            _ => {
                return Err(format!(
                    "ff job: ambiguous id prefix '{}' ({} matches)",
                    id,
                    hits.len()
                ))
            }
        }
    };
    let m = read_meta(&dir).ok_or_else(|| format!("ff job: bad meta for '{}'", id))?;
    Ok((dir, m))
}

fn job_stop(a: &Args, cx: &mut Ctx, json: bool) -> CmdResult {
    let id = a.str("id");
    if id.is_empty() {
        return Err("ff job stop: missing ID".to_string());
    }
    let (_dir, m) = find_job(&id)?;
    let pid = m.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let created = m.get("created").and_then(|v| v.as_u64());
    let alive = pid != 0 && pid_alive(pid, created);
    let ok = if alive { kill_pid(pid, created) } else { false };
    let v = obj(vec![
        ("id", vs_owned(id.clone())),
        ("pid", jnum_u(pid as u64)),
        ("alive", Value::Bool(alive)),
        ("killed", Value::Bool(ok)),
    ]);
    if json {
        let _ = writeln!(cx.out, "{}", py_json(&v));
    } else {
        let _ = writeln!(
            cx.out,
            "{} pid={} {}",
            id,
            pid,
            if ok {
                "killed"
            } else if alive {
                "kill failed"
            } else {
                "not running"
            }
        );
    }
    Ok(0)
}

fn read_tail_lines(path: &std::path::Path, n: usize) -> Vec<u8> {
    // Read backwards in chunks until we have at least n lines (scan capped at 32 MiB).
    use std::io::{Read, Seek, SeekFrom};
    const CHUNK: u64 = 65536;
    const MAX_SCAN: usize = 32 * 1024 * 1024;
    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 || n == 0 {
        return Vec::new();
    }
    let mut data: Vec<u8> = Vec::new();
    let mut pos = len;
    loop {
        let take = std::cmp::min(CHUNK, pos) as usize;
        pos -= take as u64;
        let mut chunk = vec![0u8; take];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut chunk).is_err() {
            break;
        }
        let mut merged = Vec::with_capacity(chunk.len() + data.len());
        merged.extend_from_slice(&chunk);
        merged.extend_from_slice(&data);
        data = merged;
        let nl = data.iter().filter(|&&b| b == b'\n').count();
        if nl > n || pos == 0 || data.len() >= MAX_SCAN {
            break;
        }
    }
    // str::lines()-like split: on '\n', strip trailing '\r'; trailing '\n' adds no empty line
    let mut lines: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    if data.ends_with(b"\n") {
        lines.pop();
    }
    if pos > 0 && !lines.is_empty() {
        lines.remove(0);
    } // partial first line cut by the chunk boundary
    let clean: Vec<&[u8]> = lines
        .iter()
        .map(|l| {
            if l.ends_with(b"\r") {
                &l[..l.len() - 1]
            } else {
                *l
            }
        })
        .collect();
    let start = clean.len().saturating_sub(n);
    let mut out: Vec<u8> = Vec::new();
    for (i, l) in clean[start..].iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(l);
    }
    if !out.is_empty() {
        out.push(b'\n');
    }
    out
}

fn job_logs(a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Read;
    let id = a.str("id");
    if id.is_empty() {
        return Err("ff job logs: missing ID".to_string());
    }
    let (dir, _m) = find_job(&id)?;
    let f = if a.flag("err") {
        dir.join("err.txt")
    } else {
        dir.join("out.txt")
    };
    let tailn = a.opt_i("tail").unwrap_or(0).max(0) as usize;
    if tailn > 0 {
        let out = read_tail_lines(&f, tailn);
        let _ = cx.out.write_all(&out);
        return Ok(0);
    }
    // stream the whole log in chunks — never load the entire file into memory
    let mut file = match fs::File::open(&f) {
        Ok(x) => x,
        Err(_) => return Ok(0),
    };
    let mut buf = [0u8; 65536];
    let mut last: u8 = b'\n';
    let mut any = false;
    loop {
        if crate::mcp::cancel_requested() {
            break;
        }
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                any = true;
                let _ = cx.out.write_all(&buf[..n]);
                last = buf[n - 1];
            }
            Err(_) => break,
        }
    }
    if any && last != b'\n' {
        let _ = cx.out.write_all(b"\n");
    }
    Ok(0)
}

fn job_clean(cx: &mut Ctx, json: bool) -> CmdResult {
    let jobs = list_jobs();
    let mut removed: Vec<Value> = Vec::new();
    for (id, dir, _, alive) in &jobs {
        if !*alive {
            let _ = fs::remove_dir_all(dir);
            removed.push(vs_owned(id.clone()));
        }
    }
    if json {
        let v = obj(vec![("removed", Value::Array(removed))]);
        let _ = writeln!(cx.out, "{}", py_json(&v));
    } else {
        let _ = writeln!(cx.out, "cleaned {} job(s)", removed.len());
    }
    Ok(0)
}

// --------------------------------------------------------------------------- //
// CLI front (custom parsing: `ff job start --name X -- cmd...`, `ff job list`, ...)
// --------------------------------------------------------------------------- //
pub fn cli_main(argv: &[String]) -> i32 {
    use std::io::BufWriter;
    let mut out = BufWriter::new(std::io::stdout().lock());
    let mut err = std::io::stderr();
    let mut cx = Ctx {
        out: &mut out,
        err: &mut err,
    };
    let mut a = Args::new("job");
    let mut i = 0usize;
    let mut pos: Vec<String> = Vec::new();
    let mut end_opts = false;
    while i < argv.len() {
        let t = argv[i].as_str();
        i += 1;
        if end_opts {
            pos.push(t.to_string());
            continue;
        }
        if t == "--" {
            end_opts = true;
            continue;
        }
        match t {
            "--json" => {
                a.put("json", crate::util::Val::Bool(true));
            }
            "--err" => {
                a.put("err", crate::util::Val::Bool(true));
            }
            "--name" | "--cwd" | "--shell" | "--tail" | "--id" => {
                let key = t.trim_start_matches('-').to_string();
                if i < argv.len() {
                    let v = &argv[i];
                    i += 1;
                    if key == "tail" {
                        if let Ok(n) = v.parse::<i64>() {
                            a.put("tail", crate::util::Val::Int(n));
                        }
                    } else {
                        a.put_str(&key, v);
                    }
                }
            }
            "-h" | "--help" => {
                println!("usage: ff job start|list|stop ID|logs ID|clean [options]");
                return 0;
            }
            _ if t.starts_with('-') && t.len() > 1 => {
                eprintln!("ff job: unknown option {}", t);
                return 2;
            }
            _ => pos.push(t.to_string()),
        }
    }
    if pos.is_empty() {
        eprintln!("usage: ff job start|list|stop|logs|clean");
        return 2;
    }
    a.put_str("action", &pos[0]);
    if pos.len() > 1 {
        a.put_list("cmd", &pos[1..]);
    }
    if a.opt_str("id").is_none() && pos.len() > 1 {
        a.put_str("id", &pos[1]);
    }
    let code = match cmd_job(&a, &mut cx) {
        Ok(c) => c,
        Err(m) => {
            let _ = writeln!(cx.err, "{}", m);
            1
        }
    };
    let _ = cx.out.flush();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_job_id_rejects_traversal_and_absolute_paths() {
        assert!(validate_job_id("j123456-99-0").is_ok());
        assert!(validate_job_id("j123_abc").is_ok());
        for bad in [
            "",
            ".",
            "..",
            r"..\x",
            "../x",
            r"C:\Windows",
            "/etc/passwd",
            "a/b",
            r"a\b",
        ] {
            assert!(validate_job_id(bad).is_err(), "expected rejected: {}", bad);
        }
    }
}
