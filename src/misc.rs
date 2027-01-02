// misc.rs — ff open / fetch / schedule (host-side conveniences).
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::util::{Args, CmdResult, Ctx};

// ------------------------------- open ------------------------------------- //
pub fn cmd_open(a: &Args, cx: &mut Ctx) -> CmdResult {
    let target = a.str("target");
    if target.is_empty() {
        return Err("ff open: missing PATH or URL".to_string());
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut c_void,
                op: *const u16,
                file: *const u16,
                params: *const u16,
                dir: *const u16,
                show: i32,
            ) -> isize;
        }
        let wt: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        let wo: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let r = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                wo.as_ptr(),
                wt.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        if r <= 32 {
            return Err(format!("ff open: ShellExecuteW failed (code {})", r));
        }
        let _ = writeln!(cx.out, "opened {}", target);
        Ok(0)
    }
    #[cfg(not(windows))]
    {
        let st = Command::new("xdg-open").arg(&target).status();
        match st {
            Ok(s) if s.success() => {
                let _ = writeln!(cx.out, "opened {}", target);
                Ok(0)
            }
            Ok(s) => Err(format!("ff open: xdg-open exited with {:?}", s.code())),
            Err(e) => Err(format!("ff open: cannot run xdg-open: {}", e)),
        }
    }
}

#[cfg(windows)]
fn terminate_pid(pid: u32) {
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn TerminateProcess(h: *mut std::ffi::c_void, code: u32) -> i32;
        fn CloseHandle(h: *mut std::ffi::c_void) -> i32;
    }
    unsafe {
        let h = OpenProcess(0x0001, 0, pid); // PROCESS_TERMINATE
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
fn terminate_pid(pid: u32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(pid as i32, 9);
    }
}

// ------------------------------- fetch ------------------------------------ //
pub fn cmd_fetch(a: &Args, cx: &mut Ctx) -> CmdResult {
    let url = a.str("url").trim().to_string();
    if url.is_empty() {
        return Err("ff fetch: missing URL".to_string());
    }
    if url.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err("ff fetch: URL contains invalid control characters".to_string());
    }
    // security: http(s) only, and never let the URL be parsed as curl options
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(format!(
            "ff fetch: URL must start with http:// or https:// (got '{}')",
            url
        ));
    }
    let timeout = a.float_or("timeout", 30.0);
    if !timeout.is_finite() || !(0.0..=86400.0).contains(&timeout) {
        return Err(format!(
            "ff fetch: --timeout must be a finite number in 0..86400 (got {})",
            timeout
        ));
    }
    let out = a.opt_str("out");
    if let Some(o) = &out {
        crate::fsops::reject_device_path("fetch", o)?;
    }
    let headers = a.list("header");
    for h in &headers {
        if h.trim_start().starts_with('@') {
            return Err("ff fetch: --header must not reference a local file (@...)".to_string());
        }
        if h.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
            return Err("ff fetch: --header contains invalid control characters".to_string());
        }
    }
    let curl = if cfg!(windows) {
        crate::util::sys32_path("curl.exe")
    } else {
        "curl".to_string()
    };
    let mut c = Command::new(&curl);
    // -q must be first: do not read the user's curlrc (which could add
    // unexpected options/proxy/output directives to host fetches).
    c.arg("-q")
        .arg("-g")
        .arg("-sS")
        .arg("-L")
        .arg("--proto")
        .arg("=http,https")
        .arg("--proto-redir")
        .arg("=http,https")
        .arg("--max-redirs")
        .arg("10")
        .arg("--max-time")
        .arg(format!("{}", timeout));
    for h in &headers {
        c.arg("-H").arg(h);
    }
    if let Some(o) = &out {
        c.arg("-o").arg(o);
    }
    c.arg("--").arg(&url);
    // Both modes (stdout stream and -o FILE) go through spawn + Job/watcher so
    // notifications/cancelled and EOF cleanup terminate curl instead of leaving
    // it blocked or orphaned. Stream stdout directly to the caller (bounded
    // memory); collect at most 64 KiB of stderr for diagnostics.
    if out.is_some() {
        c.stdout(Stdio::null());
    } else {
        c.stdout(Stdio::piped());
    }
    c.stderr(Stdio::piped());
    let mut child = c
        .spawn()
        .map_err(|e| format!("ff fetch: cannot run {}: {}", curl, e))?;
    // Put curl in a Job Object (KILL_ON_JOB_CLOSE) and terminate it on MCP
    // cancellation: a server that accepts the connection and never responds
    // with timeout=0 must not hold an EOF shutdown (or an abort) open.
    let job = match crate::run::winjob::Job::new() {
        Some(j) => {
            if j.assign_child(&child) {
                Some(Arc::new(j))
            } else {
                None
            }
        }
        None => None,
    };
    let pid = child.id();
    let finished = Arc::new(AtomicBool::new(false));
    let watcher = match crate::mcp::current_cancel() {
        Some(tok) => {
            let fin = finished.clone();
            let job_w = job.clone();
            Some(std::thread::spawn(move || {
                while !fin.load(Ordering::Relaxed) {
                    if tok.load(Ordering::Relaxed) {
                        match &job_w {
                            Some(j) => j.terminate(),
                            // Job assignment failed/unavailable: kill curl directly.
                            None => terminate_pid(pid),
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }))
        }
        None => None,
    };
    let mut se = match child.stderr.take() {
        Some(s) => s,
        None => return Err("ff fetch: no stderr pipe".to_string()),
    };
    let rt = std::thread::spawn(move || {
        let mut capped: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match se.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if capped.len() < 65536 {
                        let take = std::cmp::min(65536 - capped.len(), n);
                        capped.extend_from_slice(&buf[..take]);
                    }
                }
            }
        }
        capped
    });
    if let Some(mut so) = child.stdout.take() {
        let _ = std::io::copy(&mut so, &mut *cx.out);
    }
    let wait_res = child.wait();
    finished.store(true, Ordering::Relaxed);
    if let Some(w) = watcher {
        let _ = w.join();
    }
    drop(job);
    let st = wait_res.map_err(|e| format!("ff fetch: cannot wait for {}: {}", curl, e))?;
    let se_bytes = rt.join().unwrap_or_default();
    let _ = cx.err.write_all(&se_bytes);
    let code = st.code().unwrap_or(-1);
    if let Some(o) = &out {
        if code == 0 {
            let sz = std::fs::metadata(o).map(|m| m.len()).unwrap_or(0);
            let _ = writeln!(cx.out, "saved {} ({} bytes)", o, sz);
            Ok(0)
        } else {
            Err(format!("ff fetch: curl exited with code {}", code))
        }
    } else {
        Ok(code)
    }
}

// ------------------------------- schedule --------------------------------- //
fn validate_schedule_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 128
        || name == "."
        || name == ".."
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "ff schedule: invalid task name '{}' (allowed: letters, digits, '.', '_', '-'; no path separators or leading '-')",
            name
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn cmd_schedule(_a: &Args, cx: &mut Ctx) -> CmdResult {
    let _ = writeln!(cx.err, "ff schedule: Windows only");
    Ok(1)
}

#[cfg(windows)]
pub fn cmd_schedule(a: &Args, cx: &mut Ctx) -> CmdResult {
    let schtasks = crate::util::sys32_path("schtasks.exe");
    let action = a.str("action");
    let name = a.str("name");
    let tname = if name.is_empty() {
        String::new()
    } else {
        format!("ff-{}", name)
    };
    match action.as_str() {
        "list" => {
            let o = Command::new(&schtasks)
                .args(["/Query", "/FO", "CSV", "/NH"])
                .output()
                .map_err(|e| format!("ff schedule: schtasks failed: {}", e))?;
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            for line in text.lines() {
                if !line.contains("\"\\ff-") && !line.contains("\\ff-") {
                    continue;
                }
                let cols: Vec<String> = line
                    .split("\",\"")
                    .map(|s| s.trim_matches('"').to_string())
                    .collect();
                if cols.len() >= 2 {
                    let nm = cols[0].trim_start_matches('\\').to_string();
                    let _ = writeln!(
                        cx.out,
                        "{}\t{}\t{}",
                        nm,
                        cols[1],
                        cols.get(2).map(|s| s.as_str()).unwrap_or("")
                    );
                }
            }
            Ok(0)
        }
        "add" => {
            if name.is_empty() {
                return Err("ff schedule add: need a NAME".to_string());
            }
            validate_schedule_name(&name)?;
            let at = a.str("at");
            if at.is_empty() {
                return Err("ff schedule add: need --at HH:MM".to_string());
            }
            let cmd = a.str("cmd");
            if cmd.is_empty() {
                return Err("ff schedule add: need --cmd \"...\"".to_string());
            }
            let mut c = Command::new(&schtasks);
            c.arg("/Create").arg("/F").arg("/TN").arg(&tname);
            if a.flag("daily") {
                c.arg("/SC").arg("DAILY");
            } else {
                c.arg("/SC").arg("ONCE");
            }
            c.arg("/ST").arg(&at);
            if let Some(d) = a.opt_str("date") {
                c.arg("/SD").arg(d);
            }
            c.arg("/TR").arg(&cmd);
            let o = c
                .output()
                .map_err(|e| format!("ff schedule: schtasks failed: {}", e))?;
            let _ = cx.out.write_all(&o.stdout);
            let _ = cx.err.write_all(&o.stderr);
            Ok(o.status.code().unwrap_or(-1))
        }
        "del" | "delete" => {
            if name.is_empty() {
                return Err("ff schedule del: need a NAME".to_string());
            }
            validate_schedule_name(&name)?;
            let o = Command::new(&schtasks)
                .args(["/Delete", "/TN", &tname, "/F"])
                .output()
                .map_err(|e| format!("ff schedule: schtasks failed: {}", e))?;
            let _ = cx.out.write_all(&o.stdout);
            let _ = cx.err.write_all(&o.stderr);
            Ok(o.status.code().unwrap_or(-1))
        }
        other => Err(format!(
            "ff schedule: unknown action '{}' (list|add|del)",
            other
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_schedule_name_rejects_traversal() {
        assert!(validate_schedule_name("daily-backup_1.0").is_ok());
        for bad in [
            "",
            ".",
            "..",
            "-flag",
            r"..\other",
            r"a\..\b",
            "a/b",
            r"a\b",
            "bad name",
        ] {
            assert!(
                validate_schedule_name(bad).is_err(),
                "expected rejected: {}",
                bad
            );
        }
    }
}
