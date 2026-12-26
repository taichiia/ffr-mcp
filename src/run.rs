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
            info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let t0 = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err(format!("ff run: cannot start: {}", e)),
    };
    let job = winjob::Job::new();
    let job_ok = job
        .as_ref()
        .map(|j| j.assign_child(&child))
        .unwrap_or(false);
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
        let m = a.int_or("max_bytes", OUT_CAP);
        if m <= 0 {
            usize::MAX
        } else {
            m as usize
        }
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

#[cfg(windows)]
mod imp_elevate {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;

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
        // MSVCRT-style quoting for one argv element (also OK for cmd.exe).
        if !s.is_empty() && !s.contains([' ', '\t', '"', '&', '|', '<', '>', '^', '%', '!']) {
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

    fn read_file_capped(path: &std::path::Path, max_bytes: usize) -> (Vec<u8>, u64) {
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
        let tmp = std::env::temp_dir().join(format!(
            "ff-elev-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).map_err(|e| format!("ff run: {}", e))?;
        let out_f = tmp.join("out.txt");
        let err_f = tmp.join("err.txt");
        let code_f = tmp.join("code.txt");
        let wrapper = tmp.join("run.cmd");
        let has_stdin = stdin_data.is_some();
        if let Some(d) = stdin_data {
            let _ = std::fs::write(tmp.join("stdin.txt"), d);
        }
        // body that performs the actual command
        let joined = toks.join(" ");
        let mut body = String::new();
        body.push_str("@echo off\r\n");
        if let Some(c) = cwd {
            body.push_str(&format!("cd /D {} >nul\r\n", quote_arg(c)));
        }
        for e in envs {
            body.push_str(&format!("set {}\r\n", e));
        }
        match shell {
            "none" | "" => {
                let mut line = String::new();
                for (i, t) in toks.iter().enumerate() {
                    if i > 0 {
                        line.push(' ');
                    }
                    line.push_str(&quote_arg(t));
                }
                body.push_str(&line);
            }
            "cmd" => body.push_str(&joined),
            "ps" | "pwsh" => {
                let exe = if shell == "ps" {
                    crate::util::powershell_path()
                } else {
                    crate::util::path_lookup("pwsh.exe")
                };
                body.push_str(&format!(
                    "\"{}\" -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
                    exe,
                    super::ps_encoded(&joined)
                ));
            }
            other => {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(format!("ff run --elevate: unknown shell '{}'", other));
            }
        }
        if has_stdin {
            body.push_str(&format!(
                " < {}",
                quote_arg(&tmp.join("stdin.txt").to_string_lossy())
            ));
        }
        body.push_str(&format!(
            " > {} 2> {}\r\necho %ERRORLEVEL% > {}\r\n",
            quote_arg(&out_f.to_string_lossy()),
            quote_arg(&err_f.to_string_lossy()),
            quote_arg(&code_f.to_string_lossy())
        ));
        std::fs::write(&wrapper, body).map_err(|e| format!("ff run: {}", e))?;

        let verb = w("runas");
        let file = w(&crate::util::sys32_path("cmd.exe"));
        let params = w(&format!("/D /C {}", quote_arg(&wrapper.to_string_lossy())));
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
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("ff run --elevate: UAC elevation failed: {}", e));
        }
        // wait with timeout
        let mut timed_out = false;
        if sei.h_process.is_null() {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err("ff run --elevate: no process handle".to_string());
        }
        // Track the elevated wrapper in a job too, so a timeout kills the whole tree.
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
        }
        unsafe {
            CloseHandle(sei.h_process);
        }
        let (outb, out_total) = read_file_capped(&out_f, max_bytes);
        let (errb, err_total) = read_file_capped(&err_f, max_bytes);
        let _ = std::fs::remove_dir_all(&tmp);
        let ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
        let exit = if timed_out {
            124
        } else {
            // the elevated cmd's exit code is also echoed into code.txt
            std::fs::read_to_string(&code_f)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .unwrap_or(code as i32)
        };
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
}
