// watch.rs — cmd_watch: Windows ReadDirectoryChangesW live growth watcher (non-Windows: error stub)
use crate::util::{Args, CmdResult, Ctx};

#[cfg(not(windows))]
pub fn cmd_watch(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff watch: Windows only (ReadDirectoryChangesW)");
    Ok(1)
}

#[cfg(windows)]
pub fn cmd_watch(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_watch(a, cx)
}

#[cfg(windows)]
mod imp {
    use std::collections::HashMap;
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use indexmap::IndexMap;
    use serde_json::Value;

    use crate::fsops::abspath_str;
    use crate::util::{emit_rows, jnum_f, jnum_i, obj, py_fstr, vs_owned, Args, CmdResult, Ctx};

    #[allow(non_snake_case)]
    mod w {
        use std::ffi::c_void;
        pub type HANDLE = *mut c_void;
        pub type BOOL = i32;
        pub type DWORD = u32;
        pub type LPCWSTR = *const u16;
        pub type WIN32_ERROR = u32;

        #[link(name = "kernel32")]
        extern "system" {
            pub fn CreateFileW(
                lpFileName: LPCWSTR,
                dwDesiredAccess: DWORD,
                dwShareMode: DWORD,
                lpSecurityAttributes: *mut c_void,
                dwCreationDisposition: DWORD,
                dwFlagsAndAttributes: DWORD,
                hTemplateFile: HANDLE,
            ) -> HANDLE;
            pub fn ReadDirectoryChangesW(
                hDirectory: HANDLE,
                lpBuffer: *mut c_void,
                nBufferLength: DWORD,
                bWatchSubtree: BOOL,
                dwNotifyFilter: DWORD,
                lpBytesReturned: *mut DWORD,
                lpOverlapped: *mut c_void,
                lpCompletionRoutine: *mut c_void,
            ) -> BOOL;
            pub fn CancelIoEx(hFile: HANDLE, lpOverlapped: *mut c_void) -> BOOL;
            pub fn CloseHandle(hObject: HANDLE) -> BOOL;
            pub fn GetLastError() -> WIN32_ERROR;
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct Rec {
        first: Option<i64>,
        last: Option<i64>,
        hits: i64,
        added: bool,
        removed: bool,
    }

    pub fn cmd_watch(a: &Args, cx: &mut Ctx) -> CmdResult {
        let root = abspath_str(&a.str("path"));
        let seconds = a.float_or("seconds", 30.0);
        if !seconds.is_finite() || seconds < 0.0 || seconds > 86400.0 {
            return Err(format!(
                "ff watch: --seconds must be a finite number in 0..86400 (got {})",
                seconds
            ));
        }
        let top = a.int_nz("top", 30);
        let min_delta = a.int_or("min_delta", 0);
        let flags: u32 = 0x1 | 0x2 | 0x8 | 0x10; // FILE_NAME | DIR_NAME | SIZE | LAST_WRITE
        let wpath = wide(&root);
        let h = unsafe {
            w::CreateFileW(
                wpath.as_ptr(),
                0x0001, // FILE_LIST_DIRECTORY
                0x7,    // share read/write/delete
                std::ptr::null_mut(),
                3,          // OPEN_EXISTING
                0x02000000, // FILE_FLAG_BACKUP_SEMANTICS
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h == (-1isize as w::HANDLE) {
            let e = unsafe { w::GetLastError() };
            let _ = writeln!(cx.err, "ff watch: CreateFileW failed (WinError {})", e);
            return Ok(1);
        }
        let finished = Arc::new(AtomicBool::new(false));
        let fin2 = finished.clone();
        let cancel = crate::mcp::current_cancel();
        let hh = h as usize;
        let wait_secs = if seconds > 0.0 { seconds } else { 0.0 };
        let tw = thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs_f64(wait_secs);
            // Sleep in short slices so an MCP cancellation ends the watch promptly.
            while !fin2.load(Ordering::Relaxed) && Instant::now() < dl {
                if cancel
                    .as_ref()
                    .map(|c| c.load(Ordering::Relaxed))
                    .unwrap_or(false)
                {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            while !fin2.load(Ordering::Relaxed) {
                unsafe {
                    w::CancelIoEx(hh as w::HANDLE, std::ptr::null_mut());
                }
                thread::sleep(Duration::from_millis(50));
            }
        });

        let mut buf = vec![0u8; 1 << 16];
        let mut nbytes: u32 = 0;
        let mut events: IndexMap<String, Rec> = IndexMap::new();
        let mut total_events: i64 = 0;
        let mut overflow = false;
        let deadline = Instant::now() + Duration::from_secs_f64(seconds.max(0.0) + 1.0);
        while Instant::now() < deadline {
            let ok = unsafe {
                w::ReadDirectoryChangesW(
                    h,
                    buf.as_mut_ptr() as *mut std::ffi::c_void,
                    buf.len() as u32,
                    1,
                    flags,
                    &mut nbytes,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let e = unsafe { w::GetLastError() };
                if e == 995 {
                    break; // ERROR_OPERATION_ABORTED
                }
                let _ = writeln!(
                    cx.err,
                    "ff watch: ReadDirectoryChangesW failed (WinError {})",
                    e
                );
                break;
            }
            let nb = nbytes as usize;
            if nb == 0 {
                overflow = true;
                continue;
            }
            let data = &buf[..nb.min(buf.len())];
            let mut off = 0usize;
            loop {
                if off + 12 > data.len() {
                    break;
                }
                let nxt =
                    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
                        as usize;
                let action = u32::from_le_bytes([
                    data[off + 4],
                    data[off + 5],
                    data[off + 6],
                    data[off + 7],
                ]);
                let namelen = u32::from_le_bytes([
                    data[off + 8],
                    data[off + 9],
                    data[off + 10],
                    data[off + 11],
                ]) as usize;
                let nstart = off + 12;
                let nend = (nstart + namelen).min(data.len());
                let units: Vec<u16> = data[nstart..nend]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let name = String::from_utf16_lossy(&units);
                let full = PathBuf::from(&root)
                    .join(&name)
                    .to_string_lossy()
                    .into_owned();
                total_events += 1;
                let rec = events.entry(full.clone()).or_insert(Rec {
                    first: None,
                    last: None,
                    hits: 0,
                    added: false,
                    removed: false,
                });
                rec.hits += 1;
                if action == 1 {
                    rec.added = true;
                } else if action == 2 {
                    rec.removed = true;
                }
                if action == 1 || action == 3 || action == 5 {
                    let sz = fs::metadata(&full).ok().map(|m| m.len() as i64);
                    if let Some(sz) = sz {
                        if rec.first.is_none() && !rec.added {
                            rec.first = Some(if action == 1 { 0 } else { sz });
                        }
                        rec.last = Some(sz);
                    }
                }
                if action == 2 {
                    rec.removed = true;
                }
                if nxt == 0 {
                    break;
                }
                off += nxt;
            }
        }
        finished.store(true, Ordering::Relaxed);
        // Wait for the timer/cancel thread before closing the handle; otherwise it
        // could still call CancelIoEx on a handle value Windows has reused.
        let _ = tw.join();
        unsafe {
            w::CloseHandle(h);
        }

        let mut rows: Vec<Value> = Vec::new();
        let mut sortable: Vec<(i64, usize)> = Vec::new();
        let mut tmp: Vec<(Value, i64)> = Vec::new();
        for (p, rec) in &events {
            let last = rec.last.unwrap_or(0);
            let first = rec.first.unwrap_or(0);
            let mut delta = if !rec.added { last - first } else { last };
            if rec.removed && last == 0 {
                delta = -first;
            }
            let row = obj(vec![
                ("path", vs_owned(p.clone())),
                ("delta", jnum_i(delta)),
                ("size", jnum_i(last)),
                ("hits", jnum_i(rec.hits)),
                ("added", Value::Bool(rec.added)),
                ("removed", Value::Bool(rec.removed)),
            ]);
            tmp.push((row, delta));
        }
        tmp.sort_by_key(|x| std::cmp::Reverse(x.1.abs()));
        let mut sorted: Vec<(Value, i64)> = tmp;
        if top > 0 {
            sorted.truncate(top as usize);
        }
        if min_delta != 0 {
            sorted.retain(|(_, d)| d.abs() >= min_delta);
        }
        for (r, _) in &sorted {
            rows.push(r.clone());
        }
        let _ = (&mut sortable, &mut HashMap::<i32, i32>::new());

        let summary = obj(vec![
            ("path", vs_owned(root.clone())),
            ("events", jnum_i(total_events)),
            ("overflow", Value::Bool(overflow)),
            ("seconds", jnum_f(seconds)),
        ]);
        let events_n = total_events;
        let secs = seconds;
        let out = &mut *cx.out;
        let err = &mut *cx.err;
        emit_rows(
            out,
            a,
            &rows,
            Some(&summary),
            &["path", "delta", "size", "hits"],
            &mut move |w, rows, _| {
                for r in rows {
                    let _ = writeln!(
                        w,
                        "{:+}\t{}\t{}\t{}",
                        r.get("delta").and_then(|v| v.as_i64()).unwrap_or(0),
                        r.get("size").map(|v| v.to_string()).unwrap_or_default(),
                        r.get("hits").map(|v| v.to_string()).unwrap_or_default(),
                        r.get("path").and_then(|v| v.as_str()).unwrap_or("")
                    );
                }
                let _ = writeln!(
                    err,
                    "# events={} overflow={} seconds={}",
                    events_n,
                    if overflow { "True" } else { "False" },
                    py_fstr(secs)
                );
            },
        );
        Ok(0)
    }
}
