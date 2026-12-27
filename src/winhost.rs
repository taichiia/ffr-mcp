// winhost.rs — Windows-only host queries: eventlog, svc, net, sysinfo, handles.
// Raw FFI (wevtapi / advapi32 / iphlpapi / kernel32 / shell32 / setupapi) — no extra crates.
use crate::util::{Args, CmdResult, Ctx};

#[cfg(not(windows))]
pub fn cmd_eventlog(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff eventlog: Windows only");
    Ok(1)
}
#[cfg(not(windows))]
pub fn cmd_svc(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff svc: Windows only");
    Ok(1)
}
#[cfg(not(windows))]
pub fn cmd_net(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff net: Windows only");
    Ok(1)
}
#[cfg(not(windows))]
pub fn cmd_sysinfo(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff sysinfo: Windows only");
    Ok(1)
}
#[cfg(not(windows))]
pub fn cmd_handles(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff handles: Windows only");
    Ok(1)
}

#[cfg(windows)]
pub fn cmd_eventlog(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_eventlog(a, cx)
}
#[cfg(windows)]
pub fn cmd_svc(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_svc(a, cx)
}
#[cfg(windows)]
pub fn cmd_net(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_net(a, cx)
}
#[cfg(windows)]
pub fn cmd_sysinfo(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_sysinfo(a, cx)
}
#[cfg(windows)]
pub fn cmd_handles(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_handles(a, cx)
}
#[cfg(not(windows))]
pub fn cmd_restart(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff restart: Windows only");
    Ok(1)
}
#[cfg(windows)]
pub fn cmd_restart(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_restart(a, cx)
}
#[cfg(not(windows))]
pub fn relaunch_helper(_args: &[String]) -> i32 {
    1
}
#[cfg(windows)]
pub fn relaunch_helper(args: &[String]) -> i32 {
    imp::relaunch_helper(args)
}

#[cfg(windows)]
pub mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::Value;

    use crate::util::{jnum_i, jnum_u, obj, py_json, vs_owned};

    type HANDLE = *mut c_void;
    const INVALID_HANDLE: HANDLE = -1isize as HANDLE;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn from_wide(buf: &[u16]) -> String {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..n])
    }

    // ======================================================================= //
    // eventlog (wevtapi)
    // ======================================================================= //
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLastError() -> u32;
    }
    #[link(name = "wevtapi")]
    extern "system" {
        fn EvtQuery(session: HANDLE, path: *const u16, query: *const u16, flags: u32) -> HANDLE;
        fn EvtNext(
            results: HANDLE,
            count: u32,
            events: *mut HANDLE,
            timeout: u32,
            flags: u32,
            returned: *mut u32,
        ) -> i32;
        fn EvtClose(h: HANDLE) -> i32;
        fn EvtRender(
            ctx: HANDLE,
            ev: HANDLE,
            flags: u32,
            size: u32,
            buf: *mut c_void,
            used: *mut u32,
            props: *mut u32,
        ) -> i32;
        fn EvtGetPublisherMetadataProperty(
            pubm: HANDLE,
            prop: u32,
            flags: u32,
            size: u32,
            buf: *mut c_void,
            used: *mut u32,
        ) -> i32;
        fn EvtOpenPublisherMetadata(
            session: HANDLE,
            pubid: *const u16,
            logfile: *const u16,
            locale: u32,
            flags: u32,
        ) -> HANDLE;
        fn EvtFormatMessage(
            pubm: HANDLE,
            ev: HANDLE,
            msgid: u32,
            count: u32,
            names: *const c_void,
            flags: u32,
            size: u32,
            buf: *mut u16,
            used: *mut u32,
        ) -> i32;
    }

    pub fn cmd_eventlog(a: &Args, cx: &mut Ctx) -> CmdResult {
        let log = {
            let l = a.str("log");
            if l.is_empty() {
                "Application".to_string()
            } else {
                l
            }
        };
        // xpath: *[System[(EventID=N)]] or *[System[TimeCreated[timediff(@SystemTime) <= ms]]]
        let mut conds: Vec<String> = Vec::new();
        if let Some(eid) = a.opt_i("event_id") {
            conds.push(format!("EventID={}", eid));
        }
        if let Some(lev) = a.opt_i("level") {
            conds.push(format!("Level={}", lev));
        }
        if let Some(since) = a.opt_str("since") {
            let ts = crate::util::parse_since(&since)?;
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let diff = (now_ms - (ts as i64) * 1000).max(0);
            conds.push(format!("TimeCreated[timediff(@SystemTime) <= {}]", diff));
        }
        let xpath = if conds.is_empty() {
            "*".to_string()
        } else {
            format!("*[System[{}]]", conds.join(" and "))
        };
        let flags: u32 = 0x00000200 | 0x00000001; // EvtQueryReverseDirection (newest first) | EvtQueryChannelPath
        let wpath = w(&log);
        let wquery = w(&xpath);
        let hq = unsafe { EvtQuery(std::ptr::null_mut(), wpath.as_ptr(), wquery.as_ptr(), flags) };
        if hq.is_null() {
            let e = std::io::Error::last_os_error();
            return Err(format!("ff eventlog: EvtQuery failed: {}", e));
        }
        const MAX_EVENT_MAX: i64 = 10_000;
        const ERR_TIMEOUT: u32 = 1460;
        let max_raw = a.int_or("max", 50);
        if !(1..=MAX_EVENT_MAX).contains(&max_raw) {
            unsafe { EvtClose(hq) };
            return Err(format!(
                "ff eventlog: --max must be between 1 and {} (got {})",
                MAX_EVENT_MAX, max_raw
            ));
        }
        let max = max_raw as usize;
        let json = a.flag("json");
        let mut rows: Vec<Value> = Vec::new();
        let mut events: Vec<HANDLE> = vec![std::ptr::null_mut(); 32];
        let mut count_total = 0usize;
        let mut pubm_cache: std::collections::HashMap<String, HANDLE> =
            std::collections::HashMap::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if crate::mcp::cancel_requested() || std::time::Instant::now() >= deadline {
                break;
            }
            let mut returned: u32 = 0;
            let ok = unsafe { EvtNext(hq, 32, events.as_mut_ptr(), 200, 0, &mut returned) };
            if ok == 0 || returned == 0 {
                if ok == 0 {
                    let err = unsafe { GetLastError() };
                    // Timeout is not end-of-query: poll again (keeps cancellation
                    // latency at ~200 ms without losing events on slow logs).
                    if err == ERR_TIMEOUT {
                        continue;
                    }
                }
                break;
            }
            let mut cancelled = false;
            for &ev in events.iter().take(returned as usize) {
                if crate::mcp::cancel_requested() {
                    unsafe { EvtClose(ev) };
                    cancelled = true;
                    continue;
                }
                if count_total < max {
                    let mut used: u32 = 0;
                    let mut props: u32 = 0;
                    // first call with size 0 -> ERROR_INSUFFICIENT_BUFFER (122), size filled
                    unsafe {
                        EvtRender(
                            std::ptr::null_mut(),
                            ev,
                            1, /*EVENT_XML*/
                            0,
                            std::ptr::null_mut(),
                            &mut used,
                            &mut props,
                        )
                    };
                    let size: u32 = used + 2;
                    let mut buf = vec![0u8; size as usize];
                    let r = unsafe {
                        EvtRender(
                            std::ptr::null_mut(),
                            ev,
                            1,
                            size,
                            buf.as_mut_ptr() as *mut c_void,
                            &mut used,
                            &mut props,
                        )
                    };
                    let xml = if r != 0 {
                        String::from_utf16_lossy(&utf16_from_bytes(&buf[..used as usize]))
                    } else {
                        String::new()
                    };
                    let (rec, tm, lvl, eid, prov, ch) = parse_event_xml(&xml);
                    let mut msg = String::new();
                    if a.flag("messages") {
                        msg = format_message(ev, &prov, &mut pubm_cache);
                    }
                    rows.push(obj(vec![
                        ("time", vs_owned(tm)),
                        ("record", Value::Number(rec.into())),
                        ("event_id", jnum_i(eid)),
                        ("level", jnum_i(lvl)),
                        ("provider", vs_owned(prov)),
                        ("channel", vs_owned(ch)),
                        ("message", vs_owned(msg.clone())),
                    ]));
                }
                unsafe { EvtClose(ev) };
                count_total += 1;
            }
            if cancelled || count_total >= max {
                break;
            }
        }
        unsafe { EvtClose(hq) };
        for h in pubm_cache.values() {
            if !h.is_null() {
                unsafe { EvtClose(*h) };
            }
        }
        if json {
            let v = obj(vec![("log", vs_owned(log)), ("items", Value::Array(rows))]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            for r in &rows {
                let t = r.get("time").and_then(|v| v.as_str()).unwrap_or("");
                let eid = r.get("event_id").and_then(|v| v.as_i64()).unwrap_or(0);
                let lvl = r.get("level").and_then(|v| v.as_i64()).unwrap_or(0);
                let prov = r.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                let msg = r.get("message").and_then(|v| v.as_str()).unwrap_or("");
                if msg.is_empty() {
                    let _ = writeln!(cx.out, "{}\t{}\t{}\t{}", t, eid, lvl, prov);
                } else {
                    let _ = writeln!(
                        cx.out,
                        "{}\t{}\t{}\t{}\t{}",
                        t,
                        eid,
                        lvl,
                        prov,
                        msg.replace('\n', " ")
                    );
                }
            }
        }
        Ok(0)
    }

    fn utf16_from_bytes(b: &[u8]) -> Vec<u16> {
        let mut v = Vec::with_capacity(b.len() / 2);
        for ch in b.chunks_exact(2) {
            v.push(u16::from_le_bytes([ch[0], ch[1]]));
        }
        v
    }

    fn tag_text(xml: &str, tag: &str) -> Option<String> {
        let open = format!("<{}>", tag);
        let close = format!("</{}>", tag);
        let i = xml.find(&open)? + open.len();
        let j = xml[i..].find(&close)? + i;
        Some(xml[i..j].to_string())
    }

    fn tag_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
        let i = xml.find(&format!("<{}", tag))?;
        let seg = &xml[i..xml[i..].find('>')? + i];
        // EvtRender(EVENT_XML) emits single-quoted attributes (Name='...' SystemTime='...'),
        // so accept both quote styles.
        let a = format!("{}=", attr);
        let k = seg.find(&a)? + a.len();
        let q = *seg.as_bytes().get(k)?;
        if q != b'\'' && q != b'"' {
            return None;
        }
        let e = seg[k + 1..].find(q as char)? + k + 1;
        Some(seg[k + 1..e].to_string())
    }

    /// Extract System fields from Event XML (order-independent, tolerant of namespaces).
    fn parse_event_xml(xml: &str) -> (i64, String, i64, i64, String, String) {
        let sys = match xml.find("<System>") {
            Some(i) => &xml[i..],
            None => xml,
        };
        let rec = tag_text(sys, "EventRecordID")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let eid = tag_text(sys, "EventID")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let lvl = tag_text(sys, "Level")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let tm = tag_attr(sys, "TimeCreated", "SystemTime").unwrap_or_default();
        let prov = tag_attr(sys, "Provider", "Name").unwrap_or_default();
        let ch = tag_text(sys, "Channel").unwrap_or_default();
        (rec, tm, lvl, eid, prov, ch)
    }

    /// Format one event's message. Publisher metadata handles are cached per
    /// provider across events (opening one per event dominated `--messages`).
    fn format_message(
        ev: HANDLE,
        provider: &str,
        pubm_cache: &mut std::collections::HashMap<String, HANDLE>,
    ) -> String {
        unsafe {
            let pubm = match pubm_cache.get(provider).copied() {
                Some(h) => h,
                None => {
                    let wp = w(provider);
                    let h = EvtOpenPublisherMetadata(
                        std::ptr::null_mut(),
                        wp.as_ptr(),
                        std::ptr::null(),
                        0,
                        0,
                    );
                    pubm_cache.insert(provider.to_string(), h);
                    h
                }
            };
            if pubm.is_null() {
                return String::new();
            }
            let mut used: u32 = 0;
            // EvtFormatMessage(Event=1): first call with size 0 gets required size (error 15029/~ERROR_INSUFFICIENT_BUFFER)
            let _ = EvtFormatMessage(
                pubm,
                ev,
                0,
                0,
                std::ptr::null(),
                1,
                0,
                std::ptr::null_mut(),
                &mut used,
            );
            if used == 0 {
                return String::new();
            }
            let mut buf = vec![0u16; used as usize + 2];
            let r = EvtFormatMessage(
                pubm,
                ev,
                0,
                0,
                std::ptr::null(),
                1,
                buf.len() as u32,
                buf.as_mut_ptr(),
                &mut used,
            );
            if r != 0 {
                // `used` includes the terminating NUL(s); trim them.
                String::from_utf16_lossy(&buf[..used as usize])
                    .trim_end_matches('\0')
                    .to_string()
            } else {
                String::new()
            }
        }
    }

    // ======================================================================= //
    // svc — services (SCM) + startup commands scan
    // ======================================================================= //
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenSCManagerW(machine: *const u16, db: *const u16, access: u32) -> HANDLE;
        fn OpenServiceW(scm: HANDLE, name: *const u16, access: u32) -> HANDLE;
        fn EnumServicesStatusExW(
            scm: HANDLE,
            info_level: i32,
            svc_type: u32,
            svc_state: u32,
            buf: *mut u8,
            buf_size: u32,
            needed: *mut u32,
            returned: *mut u32,
            resume: *mut u32,
            group: *const u16,
        ) -> i32;
        fn QueryServiceConfigW(svc: HANDLE, cfg: *mut u8, size: u32, needed: *mut u32) -> i32;
        fn QueryServiceStatusEx(
            svc: HANDLE,
            level: i32,
            buf: *mut u8,
            size: u32,
            needed: *mut u32,
        ) -> i32;
        fn CloseServiceHandle(h: HANDLE) -> i32;
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ServiceStatusProcess {
        service_type: u32,
        current_state: u32,
        controls_accepted: u32,
        win32_exit_code: u32,
        service_specific_exit_code: u32,
        check_point: u32,
        wait_hint: u32,
        process_id: u32,
        service_flags: u32,
    }

    #[repr(C)]
    struct EnumServiceStatusProcessW {
        service_name: *const u16,
        display_name: *const u16,
        status: ServiceStatusProcess,
    }

    #[repr(C)]
    struct QueryserviceconfigW {
        service_type: u32,
        start_type: u32,
        error_control: u32,
        binary_path_name: *const u16,
        load_order_group: *const u16,
        tag_id: u32,
        dependencies: *const u16,
        service_start_name: *const u16,
        display_name: *const u16,
    }

    fn state_name(s: u32) -> &'static str {
        match s {
            1 => "stopped",
            2 => "start_pending",
            3 => "stop_pending",
            4 => "running",
            5 => "continue_pending",
            6 => "pause_pending",
            7 => "paused",
            _ => "unknown",
        }
    }
    fn start_name(s: u32) -> &'static str {
        match s {
            0 => "boot",
            1 => "system",
            2 => "auto",
            3 => "manual",
            4 => "disabled",
            _ => "unknown",
        }
    }

    /// QueryServiceConfigW on an opened service.  Retries once with the size
    /// requested via `needed` when the fixed 8 KiB buffer is too small
    /// (previously that silently fell back to start="boot"/empty path).
    unsafe fn query_svc_config(svc: HANDLE) -> Option<(u32, String, String)> {
        // Vec<u64> keeps the buffer 8-byte aligned for the struct cast below.
        let mut cbuf: Vec<u64> = vec![0; 8192 / 8];
        let mut cneed: u32 = 0;
        let mut ok = QueryServiceConfigW(
            svc,
            cbuf.as_mut_ptr() as *mut u8,
            (cbuf.len() * 8) as u32,
            &mut cneed,
        ) != 0;
        if !ok && cneed as usize > cbuf.len() * 8 && (cneed as usize) <= (1 << 20) {
            cbuf = vec![0; (cneed as usize).div_ceil(8)];
            ok = QueryServiceConfigW(
                svc,
                cbuf.as_mut_ptr() as *mut u8,
                (cbuf.len() * 8) as u32,
                &mut cneed,
            ) != 0;
        }
        if !ok {
            return None;
        }
        let cfg = &*(cbuf.as_ptr() as *const QueryserviceconfigW);
        Some((
            cfg.start_type,
            cstr_wide(cfg.binary_path_name),
            cstr_wide(cfg.service_start_name),
        ))
    }

    fn svc_startup(a: &Args, cx: &mut Ctx) -> CmdResult {
        let json = a.flag("json");
        let filter = a.str("filter").to_lowercase();
        let keys = [
            (
                "HKCU\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Run",
                "hkcu_run",
            ),
            (
                "HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Run",
                "hklm_run",
            ),
            (
                "HKLM\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Run",
                "hklm_run32",
            ),
        ];
        let mut rows: Vec<Value> = Vec::new();
        for &(kpath, origin) in &keys {
            if let Ok(h) = crate::winreg::imp::open_key(kpath) {
                for (name, ty, data) in crate::winreg::imp::enum_values(h, 500) {
                    let cmd = crate::winreg::imp::fmt_data(ty, &data);
                    if !filter.is_empty()
                        && !name.to_lowercase().contains(&filter)
                        && !cmd.to_lowercase().contains(&filter)
                    {
                        continue;
                    }
                    rows.push(obj(vec![
                        ("name", vs_owned(name)),
                        ("cmd", vs_owned(cmd)),
                        ("source", vs_owned(origin.into())),
                    ]));
                }
                crate::winreg::imp::close_key(h);
            }
        }
        if json {
            let cnt = rows.len() as u64;
            let v = obj(vec![("items", Value::Array(rows)), ("count", jnum_u(cnt))]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            let _ = writeln!(cx.out, "name\tsource\tcmd");
            for r in &rows {
                let _ = writeln!(
                    cx.out,
                    "{}\t{}\t{}",
                    r.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("source").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("cmd").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
        }
        Ok(0)
    }

    pub fn cmd_svc(a: &Args, cx: &mut Ctx) -> CmdResult {
        if a.flag("startup") {
            return svc_startup(a, cx);
        }
        let scm = unsafe {
            OpenSCManagerW(
                std::ptr::null(),
                std::ptr::null(),
                0x0001 | 0x0004, /*CONNECT|ENUMERATE*/
            )
        };
        if scm.is_null() {
            return Err(format!(
                "ff svc: OpenSCManager failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let filter = a.str("filter").to_lowercase();
        let state_want = a.str("state").to_lowercase();
        let only_running = a.flag("running");
        let json = a.flag("json");
        // `--full` adds start/path/account, which costs one OpenServiceW +
        // QueryServiceConfigW round trip per service; the default stays at the
        // enumeration data (name/display/state/pid) so it is ~1.4x faster than
        // `sc query state= all` instead of losing to it.
        let full = a.flag("full");
        let mut buf = vec![0u8; 256 * 1024];
        let mut needed: u32 = 0;
        let mut returned: u32 = 0;
        let mut resume: u32 = 0;
        let mut pending: Vec<(String, String, String, u32)> = Vec::new();
        loop {
            let ok = unsafe {
                EnumServicesStatusExW(
                    scm,
                    0,    /*SC_ENUM_PROCESS_INFO*/
                    0x30, /*WIN32*/
                    0x3,  /*STATE_ALL*/
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut needed,
                    &mut returned,
                    &mut resume,
                    std::ptr::null(),
                )
            };
            if ok == 0 && needed as usize > buf.len() {
                // grow buffer and restart enumeration from the top (we did not consume partial results)
                buf.resize(needed as usize + 1024, 0);
                resume = 0;
                continue;
            }
            if ok == 0 || returned == 0 {
                break;
            }
            let base = buf.as_ptr();
            let n = returned as usize;
            // buffer layout: n * (ENUM_SERVICE_STATUS_PROCESS = name ptr + display ptr + ServiceStatusProcess)
            let rec_size = std::mem::size_of::<EnumServiceStatusProcessW>();
            for i in 0..n {
                let rec = unsafe { &*(base.add(i * rec_size) as *const EnumServiceStatusProcessW) };
                let name_ptr = rec.service_name;
                let disp_ptr = rec.display_name;
                let st = rec.status;
                let name = cstr_wide(name_ptr);
                let disp = cstr_wide(disp_ptr);
                if !filter.is_empty()
                    && !name.to_lowercase().contains(&filter)
                    && !disp.to_lowercase().contains(&filter)
                {
                    continue;
                }
                if only_running && st.current_state != 4 {
                    continue;
                }
                if !state_want.is_empty() && state_name(st.current_state) != state_want {
                    continue;
                }
                // Config (start/path/account) needs one OpenServiceW + QueryServiceConfigW
                // round trip per service; fetch those after enumeration, in parallel.
                pending.push((
                    name,
                    disp,
                    state_name(st.current_state).to_string(),
                    st.process_id,
                ));
            }
            if ok == 0 || resume == 0 {
                break;
            }
        }
        // Parallel per-service config fetch (threads open their own SCM handles).
        let n = pending.len();
        let mut cfgs: Vec<(u32, String, String)> = vec![(0, String::new(), String::new()); n];
        if full {
            let ncpu = std::thread::available_parallelism()
                .map(|v| v.get())
                .unwrap_or(1);
            if n >= 8 && ncpu >= 2 {
                let nthr = ncpu.min(16);
                let chunk = n.div_ceil(nthr);
                std::thread::scope(|scope| {
                    for (pin, cout) in pending.chunks(chunk).zip(cfgs.chunks_mut(chunk)) {
                        scope.spawn(move || {
                            let scm2 = unsafe {
                                OpenSCManagerW(std::ptr::null(), std::ptr::null(), 0x0001)
                            };
                            if scm2.is_null() {
                                return;
                            }
                            for (i, p) in pin.iter().enumerate() {
                                let wn = w(&p.0);
                                let svc =
                                    unsafe { OpenServiceW(scm2, wn.as_ptr(), 0x0001 | 0x0004) };
                                if svc.is_null() {
                                    continue;
                                }
                                if let Some(c) = unsafe { query_svc_config(svc) } {
                                    cout[i] = c;
                                }
                                unsafe { CloseServiceHandle(svc) };
                            }
                            unsafe { CloseServiceHandle(scm2) };
                        });
                    }
                });
            } else {
                for (i, p) in pending.iter().enumerate() {
                    let wn = w(&p.0);
                    let svc = unsafe { OpenServiceW(scm, wn.as_ptr(), 0x0001 | 0x0004) };
                    if svc.is_null() {
                        continue;
                    }
                    if let Some(c) = unsafe { query_svc_config(svc) } {
                        cfgs[i] = c;
                    }
                    unsafe { CloseServiceHandle(svc) };
                }
            }
        }
        unsafe { CloseServiceHandle(scm) };
        let mut rows: Vec<Value> = Vec::with_capacity(n);
        if full {
            for (i, p) in pending.iter().enumerate() {
                let (start, path, acct) = &cfgs[i];
                rows.push(obj(vec![
                    ("name", vs_owned(p.0.clone())),
                    ("display", vs_owned(p.1.clone())),
                    ("state", vs_owned(p.2.clone())),
                    ("start", vs_owned(start_name(*start).into())),
                    ("pid", jnum_u(p.3 as u64)),
                    ("path", vs_owned(path.clone())),
                    ("account", vs_owned(acct.clone())),
                ]));
            }
        } else {
            for p in pending.iter() {
                rows.push(obj(vec![
                    ("name", vs_owned(p.0.clone())),
                    ("display", vs_owned(p.1.clone())),
                    ("state", vs_owned(p.2.clone())),
                    ("pid", jnum_u(p.3 as u64)),
                ]));
            }
        }
        if json {
            let cnt = rows.len() as u64;
            let v = obj(vec![("items", Value::Array(rows)), ("count", jnum_u(cnt))]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else if full {
            let _ = writeln!(cx.out, "name\tstate\tstart\tpid\tdisplay");
            for r in &rows {
                let _ = writeln!(
                    cx.out,
                    "{}\t{}\t{}\t{}\t{}",
                    r.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("state").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("start").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                    r.get("display").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
        } else {
            let _ = writeln!(cx.out, "name\tstate\tpid\tdisplay");
            for r in &rows {
                let _ = writeln!(
                    cx.out,
                    "{}\t{}\t{}\t{}",
                    r.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("state").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                    r.get("display").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
        }
        Ok(0)
    }

    fn cstr_wide(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut n = 0usize;
        unsafe {
            while *p.add(n) != 0 {
                n += 1;
                if n > 32768 {
                    break;
                }
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
        }
    }

    // ======================================================================= //
    // net — listening TCP ports + TCP connections (iphlpapi)
    // ======================================================================= //
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            table: *mut u8,
            size: *mut u32,
            order: i32,
            af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    fn ipv4_str(addr: u32) -> String {
        // addr is in network byte order as u32 (stored little-endian by API)
        let b = addr.to_ne_bytes();
        format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    }

    fn ipv6_str(addr: &[u8; 16], scope: u32) -> String {
        let ip = std::net::Ipv6Addr::from(*addr);
        if scope != 0 {
            format!("{}%{}", ip, scope)
        } else {
            ip.to_string()
        }
    }

    pub fn cmd_net(a: &Args, cx: &mut Ctx) -> CmdResult {
        let json = a.flag("json");
        let want = if a.flag("listen") {
            "listen".to_string()
        } else {
            String::new()
        };
        let pid_filter = a.opt_i("pid");
        // One process-name lookup per pid instead of per connection row.
        let mut pcache: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        // TCP_TABLE_OWNER_PID_LISTENER = 3 ; TCP_TABLE_OWNER_PID_ALL = 5 ; AF_INET = 2
        let mut rows: Vec<Value> = Vec::new();
        let classes: &[(u32, &str)] = &[(3, "listen"), (5, "conn")];
        for &(class, kind) in classes {
            if !want.is_empty() && want != "tcp" && want != kind && want != "all" {
                continue;
            }
            // ---- IPv4: AF_INET (2), MIB_TCPTABLE_OWNER_PID ----
            let mut size: u32 = 0;
            unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, 2, class, 0) };
            if size > 0 {
                let mut buf = vec![0u8; size as usize + 64];
                let rc =
                    unsafe { GetExtendedTcpTable(buf.as_mut_ptr(), &mut size, 0, 2, class, 0) };
                if rc == 0 {
                    let n = unsafe { *(buf.as_ptr() as *const u32) } as usize;
                    let base = unsafe { buf.as_ptr().add(4) };
                    // MIB_TCPROW_OWNER_PID: state(4) localaddr(4) localport(4) remoteaddr(4) remoteport(4) pid(4)
                    let rec = 24usize;
                    for i in 0..n {
                        let p = unsafe { base.add(i * rec) };
                        let g = |off: usize| -> u32 { unsafe { *(p.add(off) as *const u32) } };
                        let state = g(0);
                        let laddr = ipv4_str(g(4));
                        let lport = u16::from_be((g(8) & 0xffff) as u16);
                        let raddr = ipv4_str(g(12));
                        let rport = u16::from_be((g(16) & 0xffff) as u16);
                        let pid = g(20);
                        if let Some(pf) = pid_filter {
                            if pid as i64 != pf {
                                continue;
                            }
                        }
                        let st = match state {
                            1 => "established",
                            2 => "listen",
                            3 => "syn_sent",
                            4 => "syn_rcvd",
                            5 => "fin_wait1",
                            6 => "fin_wait2",
                            7 => "time_wait",
                            8 => "close",
                            9 => "close_wait",
                            10 => "last_ack",
                            11 => "closing",
                            12 => "delete_tcb",
                            _ => "-",
                        };
                        if kind == "listen" && state != 2 {
                            continue;
                        }
                        if kind == "conn" && state == 2 {
                            continue;
                        } // listeners already listed by class 3
                        rows.push(obj(vec![
                            ("proto", vs_owned("tcp".into())),
                            ("kind", vs_owned(kind.into())),
                            ("state", vs_owned(st.into())),
                            ("local", vs_owned(format!("{}:{}", laddr, lport))),
                            ("remote", vs_owned(format!("{}:{}", raddr, rport))),
                            ("pid", jnum_u(pid as u64)),
                            ("proc", vs_owned(proc_name_cached(&mut pcache, pid))),
                        ]));
                    }
                }
            }

            // ---- IPv6: AF_INET6 (23), MIB_TCP6TABLE_OWNER_PID (same class ids) ----
            let mut size6: u32 = 0;
            unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size6, 0, 23, class, 0) };
            if size6 > 0 {
                let mut buf6 = vec![0u8; size6 as usize + 64];
                let rc6 =
                    unsafe { GetExtendedTcpTable(buf6.as_mut_ptr(), &mut size6, 0, 23, class, 0) };
                if rc6 == 0 {
                    let n6 = unsafe { *(buf6.as_ptr() as *const u32) } as usize;
                    let base6 = unsafe { buf6.as_ptr().add(4) };
                    // MIB_TCP6ROW_OWNER_PID: ucLocalAddr(16) dwLocalScopeId(4) dwLocalPort(4)
                    //   ucRemoteAddr(16) dwRemoteScopeId(4) dwRemotePort(4) dwState(4) dwOwningPid(4) = 56
                    let rec6 = 56usize;
                    for i in 0..n6 {
                        let p = unsafe { base6.add(i * rec6) };
                        let g = |off: usize| -> u32 { unsafe { *(p.add(off) as *const u32) } };
                        let mut lb = [0u8; 16];
                        let mut rb = [0u8; 16];
                        unsafe {
                            std::ptr::copy_nonoverlapping(p, lb.as_mut_ptr(), 16);
                            std::ptr::copy_nonoverlapping(p.add(24), rb.as_mut_ptr(), 16);
                        }
                        let lscope = g(16);
                        let lport = u16::from_be((g(20) & 0xffff) as u16);
                        let rscope = g(40);
                        let rport = u16::from_be((g(44) & 0xffff) as u16);
                        let state = g(48);
                        let pid = g(52);
                        if let Some(pf) = pid_filter {
                            if pid as i64 != pf {
                                continue;
                            }
                        }
                        let st = match state {
                            1 => "established",
                            2 => "listen",
                            3 => "syn_sent",
                            4 => "syn_rcvd",
                            5 => "fin_wait1",
                            6 => "fin_wait2",
                            7 => "time_wait",
                            8 => "close",
                            9 => "close_wait",
                            10 => "last_ack",
                            11 => "closing",
                            12 => "delete_tcb",
                            _ => "-",
                        };
                        if kind == "listen" && state != 2 {
                            continue;
                        }
                        if kind == "conn" && state == 2 {
                            continue;
                        }
                        let la = ipv6_str(&lb, lscope);
                        let ra = ipv6_str(&rb, rscope);
                        rows.push(obj(vec![
                            ("proto", vs_owned("tcp".into())),
                            ("kind", vs_owned(kind.into())),
                            ("state", vs_owned(st.into())),
                            ("local", vs_owned(format!("[{}]:{}", la, lport))),
                            ("remote", vs_owned(format!("[{}]:{}", ra, rport))),
                            ("pid", jnum_u(pid as u64)),
                            ("proc", vs_owned(proc_name_cached(&mut pcache, pid))),
                        ]));
                    }
                }
            }
        }
        if json {
            let v = obj(vec![("items", Value::Array(rows))]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            let _ = writeln!(cx.out, "proto\tstate\tlocal\tremote\tpid\tproc");
            for r in &rows {
                let _ = writeln!(
                    cx.out,
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    r.get("kind").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("state").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("local").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("remote").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                    r.get("proc").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
        }
        Ok(0)
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> HANDLE;
        fn QueryFullProcessImageNameW(h: HANDLE, flags: u32, buf: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(h: HANDLE) -> i32;
        fn GetCurrentProcessId() -> u32;
        fn GetTickCount64() -> u64;
        fn GlobalMemoryStatusEx(m: *mut MemoryStatusEx) -> i32;
        fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
        fn GetComputerNameExW(nt: i32, buf: *mut u16, size: *mut u32) -> i32;
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            avail: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
    #[link(name = "psapi")]
    extern "system" {
        fn EnumProcesses(pids: *mut u32, cb: u32, needed: *mut u32) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetSystemMetrics(index: i32) -> i32;
    }

    fn proc_name(pid: u32) -> String {
        unsafe {
            let h = OpenProcess(0x1000 /*QUERY_LIMITED_INFORMATION*/, 0, pid);
            if h.is_null() {
                return String::new();
            }
            let mut buf = vec![0u16; 1024];
            let mut sz = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut sz);
            CloseHandle(h);
            if ok == 0 {
                return String::new();
            }
            let full = String::from_utf16_lossy(&buf[..sz as usize]);
            full.rsplit('\\').next().unwrap_or("").to_string()
        }
    }

    fn proc_name_cached(cache: &mut std::collections::HashMap<u32, String>, pid: u32) -> String {
        if let Some(v) = cache.get(&pid) {
            return v.clone();
        }
        let s = proc_name(pid);
        cache.insert(pid, s.clone());
        s
    }

    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }

    // ---- handles: find which processes have a file/dir open (Restart Manager) ---- //
    #[link(name = "rstrtmgr")]
    extern "system" {
        fn RmStartSession(session: *mut u32, flags: u32, key: *mut u16) -> u32;
        fn RmEndSession(session: u32) -> u32;
        fn RmRegisterResources(
            session: u32,
            nfiles: u32,
            files: *const *const u16,
            napps: u32,
            apps: *const c_void,
            nsvc: u32,
            svc: *const c_void,
        ) -> u32;
        fn RmGetList(
            session: u32,
            needed: *mut u32,
            returned: *mut u32,
            info: *mut c_void,
            reasons: *mut u32,
        ) -> u32;
    }

    #[repr(C)]
    struct RmUniqueProcess {
        dw_process_id: u32,
        process_start_time: [u32; 2], // FILETIME { dwLowDateTime, dwHighDateTime }: 4-byte aligned
        str_app_name: [u16; 256],
        str_service_short_name: [u16; 64],
        app_type: u32,
        app_status: u32,
        t_session_id: u32,
        b_restartable: i32,
    }

    pub fn cmd_handles(a: &Args, cx: &mut Ctx) -> CmdResult {
        let path = a.str("path");
        if path.is_empty() {
            return Err("ff handles: missing PATH".to_string());
        }
        let abs = crate::fsops::abspath_str(&path);
        let wp = w(&abs);
        let mut session: u32 = 0;
        let mut key = [0u16; 33];
        let rc = unsafe { RmStartSession(&mut session, 0, key.as_mut_ptr()) };
        if rc != 0 {
            return Err(format!("ff handles: RmStartSession failed ({})", rc));
        }
        let files = [wp.as_ptr()];
        let rc = unsafe {
            RmRegisterResources(
                session,
                1,
                files.as_ptr(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            unsafe { RmEndSession(session) };
            return Err(format!("ff handles: RmRegisterResources failed ({})", rc));
        }
        let mut needed: u32 = 0;
        let mut returned: u32 = 0;
        let mut reasons: u32 = 0;
        let mut rc = unsafe {
            RmGetList(
                session,
                &mut needed,
                &mut returned,
                std::ptr::null_mut(),
                &mut reasons,
            )
        };
        let n = needed as usize;
        let mut infos: Vec<RmUniqueProcess> = Vec::new();
        if n > 0 {
            let sz = n * std::mem::size_of::<RmUniqueProcess>();
            let mut buf = vec![0u8; sz];
            // pnProcInfo (3rd arg) is in/out: must hold the array capacity on the 2nd call.
            returned = n as u32;
            rc = unsafe {
                RmGetList(
                    session,
                    &mut needed,
                    &mut returned,
                    buf.as_mut_ptr() as *mut c_void,
                    &mut reasons,
                )
            };
            if rc == 0 {
                for i in 0..returned as usize {
                    let p = unsafe {
                        buf.as_ptr().add(i * std::mem::size_of::<RmUniqueProcess>())
                            as *const RmUniqueProcess
                    };
                    let r = unsafe { &*p };
                    infos.push(RmUniqueProcess {
                        dw_process_id: r.dw_process_id,
                        process_start_time: r.process_start_time,
                        str_app_name: r.str_app_name,
                        str_service_short_name: r.str_service_short_name,
                        app_type: r.app_type,
                        app_status: r.app_status,
                        t_session_id: r.t_session_id,
                        b_restartable: r.b_restartable,
                    });
                }
            }
        }
        unsafe { RmEndSession(session) };
        let json = a.flag("json");
        if json {
            let items: Vec<Value> = infos
                .iter()
                .map(|r| {
                    obj(vec![
                        ("pid", jnum_u(r.dw_process_id as u64)),
                        ("name", vs_owned(from_wide(&r.str_app_name))),
                        ("service", vs_owned(from_wide(&r.str_service_short_name))),
                        ("app_type", jnum_u(r.app_type as u64)),
                    ])
                })
                .collect();
            let v = obj(vec![
                ("path", vs_owned(abs)),
                ("items", Value::Array(items)),
            ]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            for r in &infos {
                let _ = writeln!(
                    cx.out,
                    "{}\t{}\t{}",
                    r.dw_process_id,
                    from_wide(&r.str_app_name),
                    from_wide(&r.str_service_short_name)
                );
            }
            if infos.is_empty() {
                let _ = writeln!(cx.out, "(no open handles found)");
            }
        }
        let _ = rc;
        Ok(0)
    }

    // ---- sysinfo ---- //
    pub fn cmd_sysinfo(a: &Args, cx: &mut Ctx) -> CmdResult {
        let json = a.flag("json");
        // CPU: current process affinity / system processor count + model from registry
        let nproc = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(0);
        let cpu_name = crate::winreg::imp::get_string(
            "HKLM\\HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0",
            "ProcessorNameString",
        )
        .unwrap_or_default();
        let mut up: u64 = 0;
        let mut kt: u64 = 0;
        let mut ut: u64 = 0;
        unsafe { GetSystemTimes(&mut up, &mut kt, &mut ut) };
        let mut ms = MemoryStatusEx {
            dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
            dw_memory_load: 0,
            ull_total_phys: 0,
            ull_avail_phys: 0,
            ull_total_page_file: 0,
            ull_avail_page_file: 0,
            ull_total_virtual: 0,
            ull_avail_virtual: 0,
            ull_avail_extended_virtual: 0,
        };
        unsafe { GlobalMemoryStatusEx(&mut ms) };
        let mut cname = vec![0u16; 256];
        let mut csz = cname.len() as u32;
        unsafe {
            GetComputerNameExW(1 /*DNS hostname*/, cname.as_mut_ptr(), &mut csz)
        };
        let host = String::from_utf16_lossy(&cname[..csz as usize]);
        let arch = std::env::consts::ARCH;
        // screen
        let (sx, sy) = unsafe { (GetSystemMetrics(0), GetSystemMetrics(1)) };
        // disks
        let mut disks: Vec<Value> = Vec::new();
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            let wr = w(&root);
            let (mut avail, mut total, mut free): (u64, u64, u64) = (0, 0, 0);
            let ok = unsafe { GetDiskFreeSpaceExW(wr.as_ptr(), &mut avail, &mut total, &mut free) };
            if ok != 0 && total > 0 {
                disks.push(obj(vec![
                    ("drive", vs_owned(root)),
                    ("total_gb", vs_owned(format!("{:.1}", total as f64 / 1e9))),
                    ("free_gb", vs_owned(format!("{:.1}", avail as f64 / 1e9))),
                    (
                        "used_pct",
                        vs_owned(format!(
                            "{:.0}",
                            100.0 * (1.0 - avail as f64 / total as f64)
                        )),
                    ),
                ]));
            }
        }
        // uptime: GetTickCount64
        let up_ms = unsafe { GetTickCount64() };
        // per-process info for this process
        let pid = unsafe { GetCurrentProcessId() };
        // admin?
        let is_admin = unsafe { is_elevated() };
        if json {
            let v = obj(vec![
                ("host", vs_owned(host)),
                ("arch", vs_owned(arch.into())),
                ("cpus", jnum_u(nproc as u64)),
                ("cpu", vs_owned(cpu_name.trim().to_string())),
                (
                    "mem_total_gb",
                    vs_owned(format!("{:.1}", ms.ull_total_phys as f64 / 1073741824.0)),
                ),
                (
                    "mem_avail_gb",
                    vs_owned(format!("{:.1}", ms.ull_avail_phys as f64 / 1073741824.0)),
                ),
                ("mem_load_pct", jnum_u(ms.dw_memory_load as u64)),
                ("screen", vs_owned(format!("{}x{}", sx, sy))),
                (
                    "uptime_h",
                    vs_owned(format!("{:.1}", up_ms as f64 / 3_600_000.0)),
                ),
                ("pid", jnum_u(pid as u64)),
                ("elevated", Value::Bool(is_admin)),
                ("tick_kernel", jnum_u(kt)),
                ("tick_user", jnum_u(ut)),
                ("tick_idle", jnum_u(up)),
                ("disks", Value::Array(disks)),
            ]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            let mem_total = format!("{:.1}", ms.ull_total_phys as f64 / 1073741824.0);
            let mem_avail = format!("{:.1}", ms.ull_avail_phys as f64 / 1073741824.0);
            let scr = format!("{}x{}", sx, sy);
            let uptime_h = format!("{:.1}", up_ms as f64 / 3_600_000.0);
            let _ = writeln!(
                cx.out,
                "host\t{}\narch\t{}\ncpus\t{}\ncpu\t{}\nmem_total_gb\t{}\nmem_avail_gb\t{}\nmem_load_pct\t{}\nscreen\t{}\nuptime_h\t{}\npid\t{}\nelevated\t{}",
                host, arch, nproc, cpu_name.trim(), mem_total, mem_avail, ms.dw_memory_load, scr, uptime_h, pid, is_admin
            );
            for d in &disks {
                let _ = writeln!(
                    cx.out,
                    "disk\t{}\t{} GB total\t{} GB free\t{}% used",
                    d.get("drive").and_then(|v| v.as_str()).unwrap_or(""),
                    d.get("total_gb").and_then(|v| v.as_str()).unwrap_or(""),
                    d.get("free_gb").and_then(|v| v.as_str()).unwrap_or(""),
                    d.get("used_pct").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
        }
        Ok(0)
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn AllocateAndInitializeSid(
            auth: *const c_void,
            n: u8,
            s0: u32,
            s1: u32,
            s2: u32,
            s3: u32,
            s4: u32,
            s5: u32,
            s6: u32,
            s7: u32,
            psid: *mut *mut c_void,
        ) -> i32;
        fn FreeSid(sid: *mut c_void) -> *mut c_void;
        fn CheckTokenMembership(tok: HANDLE, sid: *mut c_void, out: *mut i32) -> i32;
    }
    unsafe fn is_elevated() -> bool {
        let mut sid: *mut c_void = std::ptr::null_mut();
        let mut out: i32 = 0;
        // SECURITY_NT_AUTHORITY is {0, 0, 0, 0, 0, 5}; the API dereferences this pointer.
        let authority: [u8; 6] = [0, 0, 0, 0, 0, 5];
        // SECURITY_BUILTIN_DOMAIN_RID=0x20, DOMAIN_ALIAS_RID_ADMINS=0x220
        let ok = AllocateAndInitializeSid(
            authority.as_ptr() as *const c_void,
            2,
            0x20,
            0x220,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut sid,
        );
        if ok != 0 {
            CheckTokenMembership(std::ptr::null_mut(), sid, &mut out);
            FreeSid(sid);
        }
        out != 0
    }

    // ---- restart: kill processes matching a name/pid, optionally relaunch the main one ---- //
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> HANDLE;
        fn Process32FirstW(snap: HANDLE, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snap: HANDLE, entry: *mut ProcessEntry32W) -> i32;
        fn TerminateProcess(h: HANDLE, code: u32) -> i32;
        fn GetProcessTimes(
            h: HANDLE,
            ct: *mut [u32; 2],
            et: *mut [u32; 2],
            kt: *mut [u32; 2],
            ut: *mut [u32; 2],
        ) -> i32;
        fn GetApplicationUserModelId(h: HANDLE, len: *mut u32, buf: *mut u16) -> i32;
        fn IsProcessCritical(h: HANDLE, critical: *mut i32) -> i32;
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(
            h: HANDLE,
            class: u32,
            buf: *mut c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
    }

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

    fn proc_name_and_ctime(pid: u32, fallback: &str) -> (String, u64) {
        unsafe {
            let h = OpenProcess(0x1000 /*QUERY_LIMITED_INFORMATION*/, 0, pid);
            if h.is_null() {
                return (fallback.to_string(), 0);
            }
            let mut buf = vec![0u16; 1024];
            let mut sz = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut sz);
            let ctime = proc_ctime_handle(h);
            CloseHandle(h);
            let name = if ok != 0 {
                let full = String::from_utf16_lossy(&buf[..sz as usize]);
                full.rsplit('\\').next().unwrap_or("").to_string()
            } else {
                fallback.to_string()
            };
            (
                if name.is_empty() {
                    fallback.to_string()
                } else {
                    name
                },
                ctime,
            )
        }
    }

    fn list_procs() -> Vec<(u32, u32, String, u64)> {
        let mut out: Vec<(u32, u32, String, u64)> = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(0x2 /*TH32CS_SNAPPROCESS*/, 0);
            if snap.is_null() || snap == INVALID_HANDLE {
                return out;
            }
            let mut e: ProcessEntry32W = std::mem::zeroed();
            e.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
            if Process32FirstW(snap, &mut e) != 0 {
                loop {
                    let fb = from_wide(&e.sz_exe_file);
                    // Name and creation time come from the same process handle,
                    // so a PID reused mid-snapshot cannot mix two processes.
                    let (name, ctime) = proc_name_and_ctime(e.th32_process_id, &fb);
                    out.push((e.th32_process_id, e.th32_parent_process_id, name, ctime));
                    if Process32NextW(snap, &mut e) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        out
    }

    fn proc_full_path(pid: u32) -> String {
        unsafe {
            let h = OpenProcess(0x1000 /*QUERY_LIMITED_INFORMATION*/, 0, pid);
            if h.is_null() {
                return String::new();
            }
            let mut buf = vec![0u16; 1024];
            let mut sz = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut sz);
            CloseHandle(h);
            if ok == 0 {
                return String::new();
            }
            String::from_utf16_lossy(&buf[..sz as usize])
        }
    }

    fn proc_ctime_handle(h: HANDLE) -> u64 {
        unsafe {
            let mut ct = [0u32; 2];
            let mut et = [0u32; 2];
            let mut kt = [0u32; 2];
            let mut ut = [0u32; 2];
            if GetProcessTimes(h, &mut ct, &mut et, &mut kt, &mut ut) == 0 {
                return 0;
            }
            (ct[0] as u64) | ((ct[1] as u64) << 32)
        }
    }

    fn proc_ctime(pid: u32) -> u64 {
        unsafe {
            let h = OpenProcess(0x1000, 0, pid);
            if h.is_null() {
                return 0;
            }
            let c = proc_ctime_handle(h);
            CloseHandle(h);
            c
        }
    }

    // ProcessCommandLineInformation (class 60): UNICODE_STRING {u16 len, u16 max, ptr} + string
    fn proc_cmdline(pid: u32) -> Option<String> {
        unsafe {
            let h = OpenProcess(0x1000, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut needed: u32 = 0;
            let _ = NtQueryInformationProcess(h, 60, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 || needed > (1 << 20) {
                CloseHandle(h);
                return None;
            }
            let mut buf = vec![0u8; needed as usize];
            let mut got: u32 = 0;
            let st =
                NtQueryInformationProcess(h, 60, buf.as_mut_ptr() as *mut c_void, needed, &mut got);
            CloseHandle(h);
            if st != 0 || buf.len() < 16 {
                return None;
            }
            let ulen = u16::from_le_bytes([buf[0], buf[1]]) as usize;
            if ulen == 0 {
                return None;
            }
            let ptr = usize::from_le_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]);
            let base = buf.as_ptr() as usize;
            let off = if ptr >= base && ptr + ulen <= base + buf.len() {
                ptr - base
            } else if 16 + ulen <= buf.len() {
                16
            } else {
                return None;
            };
            let ws: Vec<u16> = buf[off..off + ulen]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let s = String::from_utf16_lossy(&ws);
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
    }

    // AUMID ("PackageFamilyName!AppId") of a packaged (MSIX/Store) process; "" if none.
    // Packaged apps must be relaunched by activation (explorer shell:AppsFolder\<AUMID>):
    // a direct CreateProcessW of the exe starts them head-less (verified: Codex ChatGPT.exe
    // came up with 0 renderers / no window). Notepad is packaged too but tolerated direct.
    fn proc_aumid(pid: u32) -> String {
        unsafe {
            let h = OpenProcess(0x1000, 0, pid);
            if h.is_null() {
                return String::new();
            }
            let mut len: u32 = 0;
            let mut rc = GetApplicationUserModelId(h, &mut len, std::ptr::null_mut());
            let mut out = String::new();
            if rc == 122 /*ERROR_INSUFFICIENT_BUFFER*/ && len > 0 && len <= 1024 {
                let mut buf = vec![0u16; len as usize];
                rc = GetApplicationUserModelId(h, &mut len, buf.as_mut_ptr());
                if rc == 0 {
                    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    out = String::from_utf16_lossy(&buf[..n]);
                }
            }
            CloseHandle(h);
            out
        }
    }

    fn cmdline_rest(cmd: &str) -> (String, String) {
        let t = cmd.trim_start();
        if let Some(stripped) = t.strip_prefix('"') {
            if let Some(i) = stripped.find('"') {
                let exe = stripped[..i].to_string();
                let rest = stripped[i + 1..].trim_start().to_string();
                return (exe, rest);
            }
        }
        if let Some(i) = t.find(char::is_whitespace) {
            return (t[..i].to_string(), t[i..].trim_start().to_string());
        }
        (t.to_string(), String::new())
    }

    // Schedule a detached relaunch: spawn `ffr.exe __relaunch <ms> <cwd> <cmdline>`.
    // The child is silently broken out of the app's kill-on-close job (the job carries
    // JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK; verified: children of ffr are not in it),
    // so it survives when the app and this ffr mcp process (killed with it) die.
    // NOTE: WMI Win32_Process.Create and schtasks+EncodedCommand were tried first, but
    // Kaspersky PDM blocked WMI here (PDM:Exploit.Win32.Generic) and killed ffr for
    // schtasks+encoded-powershell (PDM:Trojan.Win32.Generic) — do NOT add those back.
    fn schedule_relaunch(exe: &str, args: &str, wait_s: f64, aumid: &str) -> Result<(), String> {
        spawn_relaunch_helper(exe, args, wait_s, aumid)
    }

    fn spawn_relaunch_helper(
        exe: &str,
        args: &str,
        wait_s: f64,
        aumid: &str,
    ) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        let ms = (wait_s * 1000.0).round().max(0.0) as u64;
        let cwd = std::path::Path::new(exe)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let cur = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
        std::process::Command::new(&cur)
            .arg("__relaunch")
            .arg(ms.to_string())
            .arg(&cwd)
            .arg(exe)
            .arg(args)
            .arg(aumid)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x00000008 /*DETACHED_PROCESS*/ | 0x00000200 /*CREATE_NEW_PROCESS_GROUP*/ | 0x08000000 /*CREATE_NO_WINDOW*/)
            .spawn()
            .map_err(|e| format!("spawn __relaunch: {}", e))?;
        Ok(())
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count: u32,
        y_count: u32,
        fill_attr: u32,
        flags: u32,
        show_window: u16,
        cb_reserved2: u16,
        reserved2: *mut u8,
        std_input: HANDLE,
        std_output: HANDLE,
        std_error: HANDLE,
    }
    #[repr(C)]
    struct ProcessInformation {
        h_process: HANDLE,
        h_thread: HANDLE,
        pid: u32,
        tid: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateProcessW(
            app: *const u16,
            cmd: *mut u16,
            pa: *mut c_void,
            ta: *mut c_void,
            inherit: i32,
            flags: u32,
            env: *mut c_void,
            cwd: *const u16,
            si: *mut StartupInfoW,
            pi: *mut ProcessInformation,
        ) -> i32;
    }

    // hidden subcommand: __relaunch <sleep_ms> <cwd> <absolute exe> <args> [aumid]
    pub fn relaunch_helper(args: &[String]) -> i32 {
        let ms: u64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(1500);
        let cwd = args.get(1).map(|s| s.as_str()).unwrap_or("");
        let exe = args.get(2).map(|s| s.as_str()).unwrap_or("");
        let cmd_args = args.get(3).map(|s| s.as_str()).unwrap_or("");
        let aumid = args.get(4).map(|s| s.as_str()).unwrap_or("");
        if exe.is_empty() {
            return 2;
        }
        std::thread::sleep(std::time::Duration::from_millis(ms));
        unsafe {
            // packaged (MSIX/Store) app: activate via the shell so it gets package identity + window
            if !aumid.is_empty() {
                // absolute path: CreateProcess must not resolve explorer.exe from the CWD
                let explorer = crate::util::win_dir_path("explorer.exe");
                let line = format!("\"{}\" shell:AppsFolder\\{}", explorer, aumid);
                let mut cmd2: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
                let mut si2: StartupInfoW = std::mem::zeroed();
                si2.cb = std::mem::size_of::<StartupInfoW>() as u32;
                let mut pi2: ProcessInformation = std::mem::zeroed();
                let ok2 = CreateProcessW(
                    std::ptr::null(),
                    cmd2.as_mut_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &mut si2,
                    &mut pi2,
                );
                if ok2 != 0 {
                    CloseHandle(pi2.h_process);
                    CloseHandle(pi2.h_thread);
                    return 0;
                }
            }
            // direct start (non-packaged exe), or activation failed.
            // Pass the absolute executable as lpApplicationName so CreateProcess
            // never resolves a bare image name against the current directory.
            let quid = if exe.contains(char::is_whitespace) {
                format!("\"{}\"", exe)
            } else {
                exe.to_string()
            };
            let full = if cmd_args.is_empty() {
                quid
            } else {
                format!("{} {}", quid, cmd_args)
            };
            let mut cmd: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
            let wexe: Vec<u16> = exe.encode_utf16().chain(std::iter::once(0)).collect();
            let cw: Vec<u16> = if cwd.is_empty() {
                Vec::new()
            } else {
                cwd.encode_utf16().chain(std::iter::once(0)).collect()
            };
            let mut si: StartupInfoW = std::mem::zeroed();
            si.cb = std::mem::size_of::<StartupInfoW>() as u32;
            let mut pi: ProcessInformation = std::mem::zeroed();
            let ok = CreateProcessW(
                wexe.as_ptr(),
                cmd.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                0x00000200, /*CREATE_NEW_PROCESS_GROUP*/
                std::ptr::null_mut(),
                if cw.is_empty() {
                    std::ptr::null()
                } else {
                    cw.as_ptr()
                },
                &mut si,
                &mut pi,
            );
            if ok == 0 {
                return 1;
            }
            CloseHandle(pi.h_process);
            CloseHandle(pi.h_thread);
        }
        0
    }

    pub fn cmd_restart(a: &Args, cx: &mut Ctx) -> CmdResult {
        let name = a.str("name").trim().to_string();
        let pid_opt = a.opt_i("pid").filter(|p| *p > 0).map(|p| p as u32);
        let wait = a.float_or("wait", 2.0);
        if !wait.is_finite() || wait < 0.0 || wait > 3600.0 {
            return Err(format!(
                "ff restart: --wait must be a finite number of seconds in 0..3600 (got {})",
                wait
            ));
        }
        let relaunch = !a.flag("no_relaunch");
        let dry = a.flag("dry_run");
        let json = a.flag("json");
        if name.is_empty() && pid_opt.is_none() {
            return Err("ff restart: need a process NAME or --pid N".to_string());
        }
        let procs = list_procs();
        let me = unsafe { GetCurrentProcessId() };
        let mut targets: Vec<(u32, u32, String, u64)> = Vec::new();
        if let Some(p) = pid_opt {
            match procs.iter().find(|x| x.0 == p) {
                Some(t) => targets.push(t.clone()),
                None => return Err(format!("ff restart: no such process: pid {}", p)),
            }
        } else {
            let base = name
                .rsplit('\\')
                .next()
                .unwrap_or(&name)
                .to_ascii_lowercase();
            let want_exe = if base.ends_with(".exe") {
                base.clone()
            } else {
                format!("{}.exe", base)
            };
            let want_bare = want_exe
                .strip_suffix(".exe")
                .unwrap_or(&want_exe)
                .to_string();
            for t in &procs {
                let l = t.2.to_ascii_lowercase();
                if l == want_exe || l == want_bare {
                    targets.push(t.clone());
                }
            }
            if targets.is_empty() {
                return Err(format!("ff restart: no process named '{}'", name));
            }
        }
        let crit = [
            "[system process]",
            "system idle process",
            "system",
            "secure system",
            "registry",
            "memory compression",
            "memcompression",
            "csrss.exe",
            "csrss",
            "wininit.exe",
            "wininit",
            "services.exe",
            "services",
            "lsass.exe",
            "lsass",
            "lsaiso.exe",
            "lsaiso",
            "smss.exe",
            "smss",
            "winlogon.exe",
            "winlogon",
            "svchost.exe",
            "svchost",
            "fontdrvhost.exe",
            "fontdrvhost",
            "dwm.exe",
            "dwm",
            "ffr.exe",
        ];
        for t in &targets {
            let l = t.2.to_ascii_lowercase();
            if crit.contains(&l.as_str()) {
                return Err(format!(
                    "ff restart: refusing to kill critical/self process '{}'",
                    t.2
                ));
            }
            if t.0 == me {
                return Err("ff restart: target includes this process itself; refusing".to_string());
            }
        }
        // Hold a handle for every target from here on: Windows keeps the process
        // object (and its PID) alive while a handle is open, so TerminateProcess can
        // never land on a newer process that reused the PID. The creation time taken
        // in the snapshot guards the snapshot -> OpenProcess window.
        struct Held(HANDLE);
        impl Drop for Held {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
        }
        let held: Vec<(u32, String, Held, bool)> = targets
            .iter()
            .map(|t| {
                let h = unsafe {
                    OpenProcess(
                        0x0001 /*TERMINATE*/ | 0x1000, /*QUERY_LIMITED_INFORMATION*/
                        0,
                        t.0,
                    )
                };
                // Require a known creation time and verify it on the same handle;
                // never skip the check when GetProcessTimes failed (returns 0).
                let same = !h.is_null() && t.3 != 0 && proc_ctime_handle(h) == t.3;
                if !h.is_null() && !same {
                    unsafe { CloseHandle(h) };
                }
                (
                    t.0,
                    t.2.clone(),
                    Held(if same { h } else { std::ptr::null_mut() }),
                    same,
                )
            })
            .collect();
        // Ask Windows whether any verified target is critical (covers omissions
        // in the name list) before scheduling a relaunch or terminating anything.
        for (pid, name, h, same) in &held {
            if *same && !h.0.is_null() {
                let mut iscrit: i32 = 0;
                let ok = unsafe { IsProcessCritical(h.0, &mut iscrit) };
                if ok != 0 && iscrit != 0 {
                    return Err(format!(
                        "ff restart: refusing to kill critical process '{}' (pid {})",
                        name, pid
                    ));
                }
            }
        }
        let held_same: std::collections::HashSet<u32> =
            held.iter().filter(|x| x.3).map(|x| x.0).collect();
        // main instance = target whose parent is not itself a target; earliest created wins.
        // Only verified (held-handle) targets are eligible to be relaunched.
        let tset: std::collections::HashSet<u32> = targets.iter().map(|t| t.0).collect();
        let mut roots: Vec<&(u32, u32, String, u64)> = targets
            .iter()
            .filter(|t| !tset.contains(&t.1) && held_same.contains(&t.0))
            .collect();
        if roots.is_empty() {
            roots = targets
                .iter()
                .filter(|t| held_same.contains(&t.0))
                .collect();
        }
        roots.sort_by_key(|t| t.3);
        let mut relaunch_exe = String::new();
        let mut args = String::new();
        let mut aumid = String::new();
        let mut relaunch_err: Option<String> = None;
        if let Some(root) = roots.first() {
            let root_pid = root.0;
            let root_exe = proc_full_path(root_pid);
            let cmdline = proc_cmdline(root_pid).unwrap_or_default();
            let (cl_exe, cl_args) = if cmdline.is_empty() {
                (String::new(), String::new())
            } else {
                cmdline_rest(&cmdline)
            };
            args = cl_args;
            let is_abs = |p: &str| {
                !p.is_empty()
                    && (std::path::Path::new(p).is_absolute()
                        || (p.len() >= 3
                            && p.as_bytes()[1] == b':'
                            && (p.as_bytes()[2] == b'\\' || p.as_bytes()[2] == b'/')))
            };
            relaunch_exe = if is_abs(&root_exe) {
                root_exe
            } else if is_abs(&cl_exe) {
                cl_exe
            } else {
                String::new()
            };
            if relaunch && !relaunch_exe.is_empty() {
                aumid = proc_aumid(root_pid);
            }
        } else if relaunch {
            relaunch_err = Some("no verified target process available to relaunch".to_string());
        }

        if relaunch && relaunch_err.is_none() {
            if relaunch_exe.is_empty() {
                relaunch_err =
                    Some("could not determine the main process absolute exe path".to_string());
            } else if !dry {
                if let Err(e) = schedule_relaunch(&relaunch_exe, &args, wait, &aumid) {
                    relaunch_err = Some(e);
                }
            }
        }
        let mut kill_results: Vec<(u32, String, bool)> = Vec::new();
        if !dry {
            for (pid, name, h, same) in &held {
                let ok = *same && !h.0.is_null() && unsafe { TerminateProcess(h.0, 1) != 0 };
                kill_results.push((*pid, name.clone(), ok));
            }
        }
        let mut bad = false;
        if json {
            let mut arr: Vec<Value> = Vec::new();
            if dry {
                for t in &targets {
                    arr.push(obj(vec![
                        ("pid", jnum_u(t.0 as u64)),
                        ("name", vs_owned(t.2.clone())),
                        ("ok", Value::Bool(true)),
                    ]));
                }
            } else {
                for (p, n, ok) in &kill_results {
                    if !*ok {
                        bad = true;
                    }
                    arr.push(obj(vec![
                        ("pid", jnum_u(*p as u64)),
                        ("name", vs_owned(n.clone())),
                        ("ok", Value::Bool(*ok)),
                    ]));
                }
            }
            let rel = if relaunch {
                if relaunch_err.is_some() && !dry {
                    bad = true;
                }
                obj(vec![
                    ("scheduled", Value::Bool(relaunch_err.is_none() && !dry)),
                    ("delay", crate::util::jnum_f(wait)),
                    ("exe", vs_owned(relaunch_exe.clone())),
                    ("args", vs_owned(args.clone())),
                    ("aumid", vs_owned(aumid.clone())),
                    (
                        "error",
                        match &relaunch_err {
                            Some(e) => vs_owned(e.clone()),
                            None => Value::Null,
                        },
                    ),
                ])
            } else {
                Value::Null
            };
            let v = obj(vec![
                ("dry_run", Value::Bool(dry)),
                ("kill", Value::Array(arr)),
                ("relaunch", rel),
            ]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            if dry {
                for t in &targets {
                    let _ = writeln!(cx.out, "would-kill\t{}\t{}", t.0, t.2);
                }
            } else {
                for (p, n, ok) in &kill_results {
                    if !*ok {
                        bad = true;
                    }
                    let _ = writeln!(
                        cx.out,
                        "{}\t{}\t{}",
                        if *ok { "killed" } else { "kill-failed" },
                        p,
                        n
                    );
                }
            }
            let aumid_note = if aumid.is_empty() {
                String::new()
            } else {
                format!(" [aumid {}]", aumid)
            };
            if relaunch {
                if dry {
                    let _ = writeln!(
                        cx.out,
                        "would-relaunch\tafter {}s\t{} {}{}",
                        wait, relaunch_exe, args, aumid_note
                    );
                } else if let Some(e) = &relaunch_err {
                    bad = true;
                    let _ = writeln!(cx.err, "relaunch failed: {}", e);
                } else {
                    let _ = writeln!(
                        cx.out,
                        "relaunch\tafter {}s\t{} {}{}",
                        wait, relaunch_exe, args, aumid_note
                    );
                }
            }
        }
        Ok(if bad { 1 } else { 0 })
    }
}
