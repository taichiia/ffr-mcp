// run.rs — ff run: execute a host command with captured stdout/stderr, timeout,
// stdin, env, cwd.  Shells: none (argv), sh / bash (unix), cmd / ps / pwsh (Windows).
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::util::{jnum_f, obj, py_json, vs_owned, Args, CmdResult, Ctx};

const OUT_CAP: i64 = 196_608; // 192 KiB default capture cap per stream

// Windows Job Object: every process spawned by a `run` command inherits the job;
// TerminateJobObject kills the whole tree, including grandchildren that keep
// stdout/stderr open after the direct child exits.
#[cfg(windows)]
pub(crate) mod winjob {
    use std::ffi::c_void;

    pub struct Job(*mut c_void);

    // The job handle is thread-safe to terminate; Drop closes it once (Arc).
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        _pad: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        _pad2: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    /// Lets a child that explicitly passes CREATE_BREAKAWAY_FROM_JOB (the
    /// `ff restart` relaunch helper) leave the job; ordinary children stay in it.
    const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0800;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: u32,
            info: *mut c_void,
            len: u32,
        ) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }

    impl Job {
        pub fn new() -> Option<Job> {
            let h = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if h.is_null() {
                return None;
            }
            // Kill every remaining process when the last job handle closes (normal
            // drop, MCP stdin EOF cleanup, or this process exiting/crashing).
            let mut info: ExtendedLimitInformation = unsafe { std::mem::zeroed() };
            info.basic.limit_flags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let ok = unsafe {
                SetInformationJobObject(
                    h,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &mut info as *mut ExtendedLimitInformation as *mut c_void,
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                unsafe {
                    CloseHandle(h);
                }
                return None;
            }
            Some(Job(h))
        }
        pub fn assign_child(&self, child: &std::process::Child) -> bool {
            use std::os::windows::io::AsRawHandle;
            self.assign_handle(child.as_raw_handle())
        }
        pub fn assign_handle(&self, h: *mut c_void) -> bool {
            !h.is_null() && unsafe { AssignProcessToJobObject(self.0, h) != 0 }
        }
        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(not(windows))]
pub(crate) mod winjob {
    pub struct Job;
    impl Job {
        pub fn new() -> Option<Job> {
            None
        }
        pub fn assign_child(&self, _child: &std::process::Child) -> bool {
            false
        }
        pub fn assign_handle(&self, _h: *mut std::ffi::c_void) -> bool {
            false
        }
        pub fn terminate(&self) {}
    }
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | bytes[i + 2] as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(T[(n >> 6) as usize & 63] as char);
        s.push(T[n as usize & 63] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = (bytes[i] as u32) << 16;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push('=');
        s.push('=');
    } else if rem == 2 {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(T[(n >> 6) as usize & 63] as char);
        s.push('=');
    }
    s
}

/// PowerShell -EncodedCommand payload: UTF-16LE base64 of the script, with
/// UTF-8 console output forced so the captured bytes are UTF-8.
fn ps_encoded(script: &str) -> String {
    let full = format!(
        "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $OutputEncoding=[System.Text.Encoding]::UTF8; {}",
        script
    );
    let mut u = Vec::with_capacity(full.len() * 2);
    for c in full.encode_utf16() {
        u.extend_from_slice(&c.to_le_bytes());
    }
    b64(&u)
}

fn read_capped<R: Read>(mut r: R, max: usize) -> (Vec<u8>, u64) {
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n as u64;
                if out.len() < max {
                    let take = std::cmp::min(n, max - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
            Err(_) => break,
        }
    }
    (out, total)
}

pub fn build_command(
    shell: &str,
    toks: &[String],
    cwd: Option<&str>,
    envs: &[String],
) -> Result<Command, String> {
    let joined = toks.join(" ");
    let mut c = match shell {
        "none" | "" => {
            let mut c = Command::new(&toks[0]);
            c.args(&toks[1..]);
            c
        }
        "sh" => {
            let mut c = Command::new(crate::util::path_lookup("sh"));
            c.arg("-c").arg(&joined);
            c
        }
        "bash" => {
            let mut c = Command::new(crate::util::path_lookup("bash"));
            c.arg("-c").arg(&joined);
            c
        }
        "ps" | "pwsh" => {
            let exe = if shell == "ps" {
                if cfg!(windows) {
                    crate::util::powershell_path()
                } else {
                    crate::util::path_lookup("pwsh")
                }
            } else if cfg!(windows) {
                crate::util::path_lookup("pwsh.exe")
            } else {
                "pwsh".to_string()
            };
            let mut c = Command::new(&exe);
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &ps_encoded(&joined),
            ]);
            c
        }
        "cmd" => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let mut c = Command::new(crate::util::sys32_path("cmd.exe"));
                c.raw_arg(format!("/D /S /C \"{}\"", joined));
                c
            }
            #[cfg(not(windows))]
            {
                return Err("ff run: --shell cmd is Windows only".to_string());
            }
        }
        other => {
            return Err(format!(
                "ff run: unknown shell '{}' (choose none, sh, bash, cmd, ps, pwsh)",
                other
            ))
        }
    };
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    for e in envs {
        if let Some(k) = e.find('=') {
            c.env(&e[..k], &e[k + 1..]);
        }
    }
    Ok(c)
}

struct RunOut {
    exit: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    ms: f64,
    timed_out: bool,
    truncated: bool,
}

#[cfg(windows)]
fn resume_process(child: &std::process::Child) -> bool {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "ntdll")]
    extern "system" {
        fn NtResumeProcess(h: *mut std::ffi::c_void) -> i32;
    }
    let h = child.as_raw_handle();
    unsafe { NtResumeProcess(h) == 0 }
}

#[cfg(not(windows))]
fn resume_process(_child: &std::process::Child) -> bool {
    true
}

/// Block until the child handle is signaled (process exited) or `ms` elapses.
/// The caller re-checks timeout / cancellation after each wake-up.
#[cfg(windows)]
fn wait_child_h(child: &std::process::Child, ms: u32) {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(h: *mut std::ffi::c_void, ms: u32) -> u32;
    }
    let h = child.as_raw_handle();
    unsafe {
        WaitForSingleObject(h, ms);
    }
}

fn run_captured(
    mut cmd: Command,
    stdin_data: Option<Vec<u8>>,
    timeout: f64,
    max_bytes: usize,
) -> Result<RunOut, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    // Create the job before spawning; spawn suspended so the child cannot start
    // (or create descendants) before it is assigned to the kill-on-close job.
    let job = winjob::Job::new();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_0004); // CREATE_NO_WINDOW | CREATE_SUSPENDED
    }
    let t0 = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err(format!("ff run: cannot start: {}", e)),
    };
    let job_ok = job
        .as_ref()
        .map(|j| j.assign_child(&child))
        .unwrap_or(false);
    if !resume_process(&child) {
        kill_tree(job.as_ref(), job_ok, &mut child);
        return Err("ff run: cannot resume child process".to_string());
    }
    let wthread = child.stdin.take().map(|mut si| {
        let d = stdin_data.unwrap_or_default();
        thread::spawn(move || {
            let _ = si.write_all(&d);
        })
    });
    let so = child.stdout.take().unwrap();
    let se = child.stderr.take().unwrap();
    let (txo, rxo) = std::sync::mpsc::channel::<(Vec<u8>, u64)>();
    let (txe, rxe) = std::sync::mpsc::channel::<(Vec<u8>, u64)>();
    let rt = thread::spawn(move || {
        let _ = txo.send(read_capped(so, max_bytes));
    });
    let rt2 = thread::spawn(move || {
        let _ = txe.send(read_capped(se, max_bytes));
    });
    let deadline = if timeout.is_finite() && timeout > 0.0 {
        Duration::try_from_secs_f64(timeout)
            .ok()
            .and_then(|d| t0.checked_add(d))
    } else {
        None
    };
    let mut timed_out = false;
    let mut cancelled = false;
    let mut status_code: Option<i32> = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                status_code = Some(st.code().unwrap_or(-1));
                break;
            }
            Ok(None) => {
                if let Some(dl) = deadline {
                    if Instant::now() >= dl {
                        kill_tree(job.as_ref(), job_ok, &mut child);
                        timed_out = true;
                        break;
                    }
                }
                if crate::mcp::cancel_requested() {
                    kill_tree(job.as_ref(), job_ok, &mut child);
                    cancelled = true;
                    break;
                }
                // Block on the child handle until it exits (or ≤20 ms / the
                // deadline) instead of a 2 ms sleep poll: short commands lose the
                // polling delay, long ones stop waking 500×/s.
                #[cfg(windows)]
                {
                    let mut ms: u32 = 20;
                    if let Some(dl) = deadline {
                        let rem = dl.saturating_duration_since(Instant::now());
                        let rem_ms = rem.as_millis().min(u32::MAX as u128) as u32;
                        ms = ms.min(rem_ms.max(1));
                    }
                    wait_child_h(&child, ms);
                }
                #[cfg(not(windows))]
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
    // Collect both reader results. With a timeout this wait is bounded too:
    // grandchildren can inherit stdout/stderr and keep the pipes open long after
    // the direct child has exited.
    fn recv_bounded(
        rx: &std::sync::mpsc::Receiver<(Vec<u8>, u64)>,
        dl: Option<Instant>,
    ) -> Option<(Vec<u8>, u64)> {
        match dl {
            Some(dl) => match rx.recv_timeout(dl.saturating_duration_since(Instant::now())) {
                Ok(v) => Some(v),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Some((Vec::new(), 0)),
            },
            None => rx.recv().ok(),
        }
    }
    let mut out_res = recv_bounded(&rxo, deadline);
    let mut err_res = recv_bounded(&rxe, deadline);
    if out_res.is_none() || err_res.is_none() {
        // A descendant is holding the pipes past the deadline: kill the tree, then
        // give the readers a short grace period to deliver what they captured.
        timed_out = true;
        kill_tree(job.as_ref(), job_ok, &mut child);
        let grace = Instant::now() + Duration::from_secs(3);
        if out_res.is_none() {
            out_res = recv_bounded(&rxo, Some(grace));
        }
        if err_res.is_none() {
            err_res = recv_bounded(&rxe, Some(grace));
        }
    }
    let (outb, out_total) = out_res.unwrap_or((Vec::new(), 0));
    let (errb, err_total) = err_res.unwrap_or((Vec::new(), 0));
    if !timed_out {
        let _ = rt.join();
        let _ = rt2.join();
    }
    if let Some(h) = wthread {
        let _ = h.join();
    }
    let ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    let exit = if cancelled {
        130
    } else if timed_out {
        124
    } else {
        status_code.unwrap_or(-1)
    };
    let truncated = out_total as usize > outb.len() || err_total as usize > errb.len();
    Ok(RunOut {
        exit,
        stdout: outb,
        stderr: errb,
        ms,
        timed_out,
        truncated,
    })
}

fn kill_tree(job: Option<&winjob::Job>, job_ok: bool, child: &mut std::process::Child) {
    if job_ok {
        if let Some(j) = job {
            j.terminate();
        }
    } else {
        #[cfg(windows)]
        {
            // fallback when the process could not be assigned to a job
            use std::os::windows::process::CommandExt as _;
            let pid = child.id().to_string();
            let _ = std::process::Command::new(crate::util::sys32_path("taskkill.exe"))
                .args(["/PID", &pid, "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x0800_0000 /*CREATE_NO_WINDOW*/)
                .status();
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn emit_run(a: &Args, cx: &mut Ctx, r: &RunOut) -> CmdResult {
    if a.flag("json") {
        let v = obj(vec![
            ("exit", Value::Number(r.exit.into())),
            (
                "stdout",
                vs_owned(String::from_utf8_lossy(&r.stdout).into_owned()),
            ),
            (
                "stderr",
                vs_owned(String::from_utf8_lossy(&r.stderr).into_owned()),
            ),
            ("ms", jnum_f(r.ms)),
            ("timed_out", Value::Bool(r.timed_out)),
            ("truncated", Value::Bool(r.truncated)),
        ]);
        let _ = writeln!(cx.out, "{}", py_json(&v));
    } else {
        let _ = cx.out.write_all(&r.stdout);
        let _ = cx.err.write_all(&r.stderr);
    }
    Ok(r.exit)
}

pub fn cmd_run(a: &Args, cx: &mut Ctx) -> CmdResult {
    let toks = a.list("cmd");
    if toks.is_empty() {
        return Err("ff run: missing command".to_string());
    }
    let shell = {
        let s = a.str("shell");
        if s.is_empty() {
            "none".to_string()
        } else {
            s
        }
    };
    let cwd = a.opt_str("cwd");
    let timeout = a.float_or("timeout", 0.0);
    let max_bytes = {
        const MAX_CAPTURE_CAP: i64 = 64 * 1024 * 1024;
        let m = a.int_or("max_bytes", OUT_CAP);
        if m <= 0 || m > MAX_CAPTURE_CAP {
            return Err(format!(
                "ff run: --max-bytes must be between 1 and {} (got {})",
                MAX_CAPTURE_CAP, m
            ));
        }
        m as usize
    };
    let stdin_data: Option<Vec<u8>> = if let Some(s) = a.opt_str("stdin") {
        if s == "-" {
            let mut b = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut b);
            Some(b)
        } else {
            Some(s.into_bytes())
        }
    } else if let Some(f) = a.opt_str("stdin_file") {
        crate::fsops::reject_device_path("run", &f)?;
        Some(std::fs::read(&f).map_err(|e| format!("ff run: {}", crate::util::py_oserr(&e, &f)))?)
    } else {
        None
    };
    let envs = a.list("env");
    if a.flag("elevate") {
        return elevate_run(
            &shell,
            &toks,
            cwd.as_deref(),
            &envs,
            stdin_data,
            timeout,
            max_bytes,
            a,
            cx,
        );
    }
    let cmd = build_command(&shell, &toks, cwd.as_deref(), &envs)?;
    let r = run_captured(cmd, stdin_data, timeout, max_bytes)?;
    emit_run(a, cx, &r)
}

// --------------------------------------------------------------------------- //
// --elevate (Windows UAC via ShellExecuteExW "runas"): write a temp wrapper .cmd
// that redirects output to temp files, run it elevated, wait, read the files.
// --------------------------------------------------------------------------- //
#[cfg(not(windows))]
fn elevate_run(
    _shell: &str,
    _toks: &[String],
    _cwd: Option<&str>,
    _envs: &[String],
    _stdin_data: Option<Vec<u8>>,
    _timeout: f64,
    _max_bytes: usize,
    _a: &Args,
    _cx: &mut Ctx,
) -> CmdResult {
    Err("ff run: --elevate is Windows only".to_string())
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn elevate_run(
    shell: &str,
    toks: &[String],
    cwd: Option<&str>,
    envs: &[String],
    stdin_data: Option<Vec<u8>>,
    timeout: f64,
    max_bytes: usize,
    a: &Args,
    cx: &mut Ctx,
) -> CmdResult {
    imp_elevate::elevate_run(
        shell, toks, cwd, envs, stdin_data, timeout, max_bytes, a, cx,
    )
}

pub fn elev_helper(args: &[String]) -> i32 {
    #[cfg(windows)]
    {
        imp_elevate::helper_main(args)
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        1
    }
}

#[cfg(windows)]
mod imp_elevate {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut c_void,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        hkey_class: *mut c_void,
        dw_hot_key: u32,
        u_icon: *mut c_void,
        h_process: *mut c_void,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(p: *mut ShellExecuteInfoW) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
        fn GetExitCodeProcess(h: *mut c_void, code: *mut u32) -> i32;
        fn GetProcessId(h: *mut c_void) -> u32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }

    fn w(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn quote_arg(s: &str) -> String {
        // MSVCRT-style quoting for one argv element.
        if !s.is_empty() && !s.contains([' ', '\t', '"']) {
            return s.to_string();
        }
        let mut out = String::from("\"");
        let mut bs = 0usize;
        for ch in s.chars() {
            if ch == '\\' {
                bs += 1;
            } else if ch == '"' {
                for _ in 0..bs * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                bs = 0;
            } else {
                for _ in 0..bs {
                    out.push('\\');
                }
                out.push(ch);
                bs = 0;
            }
        }
        for _ in 0..bs * 2 {
            out.push('\\');
        }
        out.push('"');
        out
    }

    fn read_file_capped(path: &Path, max_bytes: usize) -> (Vec<u8>, u64) {
        let mut f = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(_) => return (Vec::new(), 0),
        };
        let mut out: Vec<u8> = Vec::new();
        let mut buf = [0u8; 65536];
        let mut total = 0u64;
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n as u64;
                    if out.len() < max_bytes {
                        let take = std::cmp::min(n, max_bytes - out.len());
                        out.extend_from_slice(&buf[..take]);
                    }
                }
                Err(_) => break,
            }
        }
        (out, total)
    }

    struct TempCleanup(PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn clean_current_exe() -> Result<String, String> {
        let p = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
        let s = p.to_string_lossy().into_owned();
        if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
            Ok(format!("\\\\{}", rest))
        } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
            Ok(rest.to_string())
        } else {
            Ok(s)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn elevate_run(
        shell: &str,
        toks: &[String],
        cwd: Option<&str>,
        envs: &[String],
        stdin_data: Option<Vec<u8>>,
        timeout: f64,
        max_bytes: usize,
        a: &Args,
        cx: &mut Ctx,
    ) -> CmdResult {
        let tmp_base = std::env::temp_dir();
        let pid = std::process::id();
        let mut nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = loop {
            let cand = tmp_base.join(format!("ff-elev-{}-{}", pid, nonce));
            match std::fs::create_dir(&cand) {
                Ok(()) => break cand,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    nonce = nonce.wrapping_add(1);
                }
                Err(e) => return Err(format!("ff run: {}", e)),
            }
        };
        let _cleanup = TempCleanup(tmp.clone());
        let out_f = tmp.join("out.txt");
        let err_f = tmp.join("err.txt");
        let stdin_f = tmp.join("stdin.txt");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&out_f)
            .map_err(|e| format!("ff run: {}", e))?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&err_f)
            .map_err(|e| format!("ff run: {}", e))?;
        let has_stdin = stdin_data.is_some();
        if let Some(d) = &stdin_data {
            let mut sf = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&stdin_f)
                .map_err(|e| format!("ff run: {}", e))?;
            sf.write_all(d).map_err(|e| format!("ff run: {}", e))?;
        }
        let timeout_opt = if timeout.is_finite() && timeout > 0.0 {
            Some(timeout)
        } else {
            None
        };
        // The elevated helper (this same ffr binary, hidden __elevrun subcommand)
        // receives argv/cwd/env as structured JSON and spawns the target directly,
        // so shell=none arguments never pass through cmd.exe's parser. Its SHA-256
        // digest is passed on the UAC-approved command line so a medium-integrity
        // process cannot tamper with config.json during the prompt window.
        let cfg = serde_json::json!({
            "shell": shell,
            "toks": toks,
            "cwd": cwd,
            "env": envs,
            "timeout": timeout_opt,
            "stdin_path": if has_stdin { Some(stdin_f.to_string_lossy().into_owned()) } else { None },
            "stdout_path": out_f.to_string_lossy().into_owned(),
            "stderr_path": err_f.to_string_lossy().into_owned(),
        });
        let cfg_bytes = serde_json::to_vec(&cfg).map_err(|e| format!("ff run: {}", e))?;
        let cfg_sha = crate::update::sha256_bytes(&cfg_bytes);
        let cfg_path = tmp.join("config.json");
        {
            let mut cf = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&cfg_path)
                .map_err(|e| format!("ff run: {}", e))?;
            cf.write_all(&cfg_bytes)
                .map_err(|e| format!("ff run: {}", e))?;
            cf.sync_all().map_err(|e| format!("ff run: {}", e))?;
        }

        let helper = clean_current_exe()?;
        let verb = w("runas");
        let file = w(&helper);
        let params = w(&format!(
            "__elevrun {} --sha256 {}",
            quote_arg(&cfg_path.to_string_lossy()),
            cfg_sha
        ));
        let mut sei = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: 0x0000_0040, // SEE_MASK_NOCLOSEPROCESS
            hwnd: std::ptr::null_mut(),
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: params.as_ptr(),
            lp_directory: std::ptr::null(),
            n_show: 0, // SW_HIDE
            h_inst_app: std::ptr::null_mut(),
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: std::ptr::null_mut(),
            dw_hot_key: 0,
            u_icon: std::ptr::null_mut(),
            h_process: std::ptr::null_mut(),
        };
        let t0 = Instant::now();
        let ok = unsafe { ShellExecuteExW(&mut sei) };
        if ok == 0 {
            let e = std::io::Error::last_os_error();
            return Err(format!("ff run --elevate: UAC elevation failed: {}", e));
        }
        if sei.h_process.is_null() {
            return Err("ff run --elevate: no process handle".to_string());
        }
        let mut timed_out = false;
        // Track the elevated helper in a job too, so a timeout kills the tree.
        let job = super::winjob::Job::new();
        let job_ok = job
            .as_ref()
            .map(|j| j.assign_handle(sei.h_process))
            .unwrap_or(false);
        loop {
            let r = unsafe { WaitForSingleObject(sei.h_process, 50) };
            if r == 0 {
                break;
            }
            if crate::mcp::cancel_requested()
                || (timeout.is_finite() && timeout > 0.0 && t0.elapsed().as_secs_f64() > timeout)
            {
                timed_out = true;
                if job_ok {
                    if let Some(j) = &job {
                        j.terminate();
                    }
                } else {
                    let pid = unsafe { GetProcessId(sei.h_process) };
                    if pid != 0 {
                        let _ = std::process::Command::new(crate::util::sys32_path("taskkill.exe"))
                            .args(["/PID", &pid.to_string(), "/T", "/F"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .creation_flags(0x0800_0000)
                            .status();
                    }
                }
                unsafe {
                    WaitForSingleObject(sei.h_process, 3000);
                }
                break;
            }
        }
        let mut code: u32 = 0;
        if !timed_out {
            unsafe {
                GetExitCodeProcess(sei.h_process, &mut code);
            }
            if code == 124 {
                timed_out = true;
            }
        }
        unsafe {
            CloseHandle(sei.h_process);
        }
        let (outb, out_total) = read_file_capped(&out_f, max_bytes);
        let (errb, err_total) = read_file_capped(&err_f, max_bytes);
        let ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
        let exit = if timed_out { 124 } else { code as i32 };
        let truncated = out_total as usize > outb.len() || err_total as usize > errb.len();
        let r = RunOut {
            exit,
            stdout: outb,
            stderr: errb,
            ms,
            timed_out,
            truncated,
        };
        super::emit_run(a, cx, &r)
    }

    fn is_reparse_point(md: &std::fs::Metadata) -> bool {
        use std::os::windows::fs::MetadataExt;
        md.file_type().is_symlink() || (md.file_attributes() & 0x400 != 0)
    }

    /// Open a helper output file strictly inside `cfg_dir` without following
    /// symlinks or junctions, refusing device/pipe paths and truncating only
    /// after verifying the opened handle is a regular non-reparse file.
    fn open_helper_output(p: &str, cfg_dir: &Path) -> Result<std::fs::File, String> {
        use std::os::windows::fs::OpenOptionsExt;
        if crate::fsops::is_device_or_pipe_path(p) {
            return Err(format!("refusing device/pipe output path '{}'", p));
        }
        let target = Path::new(p);
        let parent = target
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .ok_or_else(|| format!("output path has no parent directory: '{}'", p))?;
        let parent_canon =
            std::fs::canonicalize(parent).map_err(|e| format!("cannot resolve parent: {}", e))?;
        if parent_canon != cfg_dir {
            return Err("output path must stay inside config directory".to_string());
        }
        if let Ok(md) = std::fs::symlink_metadata(target) {
            if is_reparse_point(&md) || md.is_dir() {
                return Err(format!("refusing symlink/reparse output path '{}'", p));
            }
        }
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
            .open(target)
            .map_err(|e| format!("{}", e))?;
        let md = f.metadata().map_err(|e| format!("{}", e))?;
        if is_reparse_point(&md) || md.is_dir() {
            return Err(format!("refusing reparse/directory output path '{}'", p));
        }
        f.set_len(0).map_err(|e| format!("{}", e))?;
        Ok(f)
    }

    // Hidden helper entry: __elevrun <config.json> --sha256 <hex>.  Runs with the
    // user's elevated token (invoked via ShellExecuteExW runas), verifies the
    // config digest passed on the UAC-approved command line, and executes the
    // configured command directly with stdin/stdout/stderr redirected to files.
    pub fn helper_main(args: &[String]) -> i32 {
        let (Some(cfg_path), Some(flag), Some(expected_sha)) =
            (args.first(), args.get(1), args.get(2))
        else {
            return 2;
        };
        if flag != "--sha256"
            || expected_sha.len() != 64
            || !expected_sha.chars().all(|c| c.is_ascii_hexdigit())
            || args.len() != 3
        {
            return 2;
        }
        if crate::fsops::is_device_or_pipe_path(cfg_path) {
            return 2;
        }
        let cfg_dir = match Path::new(cfg_path)
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .and_then(|d| std::fs::canonicalize(d).ok())
        {
            Some(d) => d,
            None => return 2,
        };
        let raw = match std::fs::read(cfg_path) {
            Ok(b) => b,
            Err(_) => return 2,
        };
        if !crate::update::sha256_bytes(&raw).eq_ignore_ascii_case(expected_sha) {
            return 2;
        }
        let cfg: serde_json::Value = match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(_) => return 2,
        };
        let shell = cfg.get("shell").and_then(|v| v.as_str()).unwrap_or("none");
        let toks: Vec<String> = cfg
            .get("toks")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if toks.is_empty() {
            return 2;
        }
        let cwd = cfg
            .get("cwd")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let envs: Vec<String> = cfg
            .get("env")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let timeout = cfg
            .get("timeout")
            .and_then(|v| v.as_f64())
            .filter(|t| t.is_finite() && *t > 0.0);
        let stdin_path = cfg.get("stdin_path").and_then(|v| v.as_str());
        let out_path = cfg.get("stdout_path").and_then(|v| v.as_str());
        let err_path = cfg.get("stderr_path").and_then(|v| v.as_str());

        let write_err = |msg: &str| {
            if let Some(p) = err_path {
                if let Ok(mut f) = open_helper_output(p, &cfg_dir) {
                    let _ = f.write_all(msg.as_bytes());
                }
            }
        };

        let mut cmd = match shell {
            "none" | "" => {
                let mut c = Command::new(&toks[0]);
                c.args(&toks[1..]);
                c
            }
            "cmd" => {
                let mut c = Command::new(crate::util::sys32_path("cmd.exe"));
                c.raw_arg(format!("/D /S /C \"{}\"", toks.join(" ")));
                c
            }
            "ps" | "pwsh" => {
                let exe = if shell == "ps" {
                    crate::util::powershell_path()
                } else {
                    crate::util::path_lookup("pwsh.exe")
                };
                let mut c = Command::new(exe);
                c.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-EncodedCommand",
                    &super::ps_encoded(&toks.join(" ")),
                ]);
                c
            }
            other => {
                write_err(&format!("ff run --elevate: unknown shell '{}'", other));
                return 2;
            }
        };
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        for e in &envs {
            if let Some((k, v)) = e.split_once('=') {
                cmd.env(k, v);
            }
        }
        if let Some(sp) = stdin_path {
            if crate::fsops::is_device_or_pipe_path(sp) {
                write_err("ff run: refusing device/pipe stdin path");
                return 1;
            }
            match std::fs::File::open(sp) {
                Ok(f) => {
                    cmd.stdin(Stdio::from(f));
                }
                Err(e) => {
                    write_err(&format!("ff run: cannot open stdin file: {}", e));
                    return 1;
                }
            }
        } else {
            cmd.stdin(Stdio::null());
        }
        if let Some(p) = out_path {
            match open_helper_output(p, &cfg_dir) {
                Ok(f) => {
                    cmd.stdout(Stdio::from(f));
                }
                Err(e) => {
                    write_err(&format!("ff run: cannot create stdout file: {}", e));
                    return 1;
                }
            }
        }
        if let Some(p) = err_path {
            match open_helper_output(p, &cfg_dir) {
                Ok(f) => {
                    cmd.stderr(Stdio::from(f));
                }
                Err(_) => return 1,
            }
        }
        cmd.creation_flags(0x0800_0000 | 0x0000_0004); // CREATE_NO_WINDOW | CREATE_SUSPENDED
        let job = winjob::Job::new();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                write_err(&format!("ff run: cannot start: {}", e));
                return 1;
            }
        };
        let job_ok = job
            .as_ref()
            .map(|j| j.assign_child(&child))
            .unwrap_or(false);
        if !super::resume_process(&child) {
            super::kill_tree(job.as_ref(), job_ok, &mut child);
            write_err("ff run: cannot resume child process");
            return 1;
        }
        let deadline = timeout
            .and_then(|t| Duration::try_from_secs_f64(t).ok())
            .and_then(|d| Instant::now().checked_add(d));
        loop {
            match child.try_wait() {
                Ok(Some(st)) => return st.code().unwrap_or(1),
                Ok(None) => {
                    if let Some(dl) = deadline {
                        if Instant::now() >= dl {
                            super::kill_tree(job.as_ref(), job_ok, &mut child);
                            return 124;
                        }
                    }
                    let ms = match deadline {
                        Some(dl) => dl
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .clamp(1, 50) as u32,
                        None => 50,
                    };
                    super::wait_child_h(&child, ms);
                }
                Err(e) => {
                    write_err(&format!("ff run: wait failed: {}", e));
                    return 1;
                }
            }
        }
    }
}
