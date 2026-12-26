// usn.rs — cmd_usn: Windows NTFS USN journal changes since a time (non-Windows: error stub)
use crate::util::{Args, CmdResult, Ctx};

#[cfg(not(windows))]
pub fn cmd_usn(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff usn: Windows only");
    Ok(1)
}

#[cfg(windows)]
pub fn cmd_usn(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_usn(a, cx)
}

#[cfg(windows)]
mod imp {
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use crate::util::{
        emit_rows, jnum_i, now_f, obj, parse_since, tstr, vs_owned, Args, CmdResult, Ctx,
    };

    #[allow(non_snake_case)]
    mod w {
        use std::ffi::c_void;
        pub type HANDLE = *mut c_void;
        pub type BOOL = i32;
        pub type DWORD = u32;
        pub type LPCWSTR = *const u16;
        pub type LPVOID = *mut c_void;

        #[link(name = "kernel32")]
        extern "system" {
            pub fn CreateFileW(
                lpFileName: LPCWSTR,
                dwDesiredAccess: DWORD,
                dwShareMode: DWORD,
                lpSecurityAttributes: LPVOID,
                dwCreationDisposition: DWORD,
                dwFlagsAndAttributes: DWORD,
                hTemplateFile: HANDLE,
            ) -> HANDLE;
            pub fn DeviceIoControl(
                hDevice: HANDLE,
                dwIoControlCode: DWORD,
                lpInBuffer: LPVOID,
                nInBufferSize: DWORD,
                lpOutBuffer: LPVOID,
                nOutBufferSize: DWORD,
                lpBytesReturned: *mut DWORD,
                lpOverlapped: LPVOID,
            ) -> BOOL;
            pub fn CloseHandle(hObject: HANDLE) -> BOOL;
            pub fn GetLastError() -> u32;
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn rd_u16(b: &[u8], o: usize) -> u16 {
        u16::from_le_bytes([b[o], b[o + 1]])
    }
    fn rd_u32(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
    }
    fn rd_u64(b: &[u8], o: usize) -> u64 {
        u64::from_le_bytes([
            b[o],
            b[o + 1],
            b[o + 2],
            b[o + 3],
            b[o + 4],
            b[o + 5],
            b[o + 6],
            b[o + 7],
        ])
    }

    struct UsnRec {
        frn: u64,
        par: u64,
        usn: i64,
        ts: u64,
        reason: u32,
        #[allow(dead_code)]
        attrs: u32,
        name: String,
    }

    const REASON_BITS: [(u32, &str); 17] = [
        (0x1, "data_overwrite"),
        (0x2, "data_extend"),
        (0x4, "data_truncate"),
        (0x10, "named_data_overwrite"),
        (0x20, "named_data_extend"),
        (0x40, "named_data_truncate"),
        (0x100, "file_create"),
        (0x200, "file_delete"),
        (0x400, "ea_change"),
        (0x800, "security_change"),
        (0x1000, "rename_old"),
        (0x2000, "rename_new"),
        (0x4000, "indexable_change"),
        (0x8000, "basic_info_change"),
        (0x10000, "hardlink_change"),
        (0x20000, "compression_change"),
        (0, ""),
    ];

    fn reason_str(mask: u32) -> String {
        let names: Vec<&str> = REASON_BITS
            .iter()
            .filter(|(b, _)| *b != 0 && (mask & *b) != 0)
            .map(|(_, n)| *n)
            .collect();
        if names.is_empty() {
            format!("0x{:x}", mask)
        } else {
            names.join(",")
        }
    }

    fn parse_usn_records(buf: &[u8], start: usize, end: usize) -> Vec<UsnRec> {
        let mut out = Vec::new();
        let mut off = start;
        while off + 4 <= end {
            let rec_len = rd_u32(buf, off) as usize;
            if rec_len < 60 || off + rec_len > end {
                break;
            }
            let major = rd_u16(buf, off + 4);
            let (frn, par, usn, ts, reason, attrs, nlen, noff) = if major == 2 {
                (
                    rd_u64(buf, off + 8),
                    rd_u64(buf, off + 16),
                    rd_u64(buf, off + 24) as i64,
                    rd_u64(buf, off + 32),
                    rd_u32(buf, off + 40),
                    rd_u32(buf, off + 52),
                    rd_u16(buf, off + 56),
                    rd_u16(buf, off + 58),
                )
            } else if major == 3 {
                (
                    rd_u64(buf, off + 8),
                    rd_u64(buf, off + 24),
                    rd_u64(buf, off + 40) as i64,
                    rd_u64(buf, off + 48),
                    rd_u32(buf, off + 56),
                    rd_u32(buf, off + 68),
                    rd_u16(buf, off + 72),
                    rd_u16(buf, off + 74),
                )
            } else {
                off += rec_len;
                continue;
            };
            let ns = off + noff as usize;
            let ne = (ns + nlen as usize).min(end);
            let mut units: Vec<u16> = Vec::new();
            let mut i = ns;
            while i + 1 < ne {
                units.push(u16::from_le_bytes([buf[i], buf[i + 1]]));
                i += 2;
            }
            out.push(UsnRec {
                frn,
                par,
                usn,
                ts,
                reason,
                attrs,
                name: String::from_utf16_lossy(&units),
            });
            off += rec_len;
        }
        out
    }

    const MAX_USN_RECORDS: usize = 100_000;
    const MAX_MFT_ENTRIES: usize = 500_000;
    const USN_TIME_LIMIT: Duration = Duration::from_secs(30);

    pub fn cmd_usn(a: &Args, cx: &mut Ctx) -> CmdResult {
        let drive_raw = a.opt_str("drive").unwrap_or_else(|| "C".to_string());
        let trimmed = drive_raw.trim_end_matches([':', '\\', '/']);
        let drive: String = trimmed.to_uppercase().chars().take(1).collect();
        let drive = if drive.is_empty() {
            "C".to_string()
        } else {
            drive
        };
        // Parse --since before opening the volume handle so an invalid value
        // cannot leak the handle on early return.
        let since_epoch = match a.opt_str("since").filter(|s| !s.is_empty()) {
            Some(s) => parse_since(&s)?,
            None => now_f() - 24.0 * 3600.0,
        };
        let since_ft = ((since_epoch + 11644473600.0) * 10_000_000.0) as i64;
        let t_start = Instant::now();
        let vol = format!("\\\\.\\{}:", drive);

        let wvol = wide(&vol);
        let h = unsafe {
            w::CreateFileW(
                wvol.as_ptr(),
                0x80000000,
                0x7,
                std::ptr::null_mut(),
                3,
                0,
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h == (-1isize as w::HANDLE) {
            let err = unsafe { w::GetLastError() };
            let _ = writeln!(
                cx.err,
                "ff usn: cannot open {} (WinError {}). Run from an elevated (Administrator) prompt.",
                vol, err
            );
            return Ok(1);
        }

        let mut ret: u32 = 0;
        let mut jbuf = [0u8; 1024];
        let ok = unsafe {
            w::DeviceIoControl(
                h,
                0x000900F4, // FSCTL_QUERY_USN_JOURNAL
                std::ptr::null_mut(),
                0,
                jbuf.as_mut_ptr() as *mut c_void,
                1024,
                &mut ret,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { w::GetLastError() };
            let _ = writeln!(
                cx.err,
                "ff usn: query journal failed (WinError {}). Is the USN journal enabled on {}:? (fsutil usn createjournal {}:)",
                err, drive, drive
            );
            unsafe {
                w::CloseHandle(h);
            }
            return Ok(1);
        }
        let jid = rd_u64(&jbuf, 0);
        let first_usn = rd_u64(&jbuf, 8) as i64;
        let next_usn = rd_u64(&jbuf, 16) as i64;

        let mut buf = vec![0u8; 1 << 20];
        let mut records: Vec<UsnRec> = Vec::new();
        let mut start_usn = first_usn;
        let mut sanity = 0u32;
        let mut capped = false;
        while start_usn < next_usn && sanity < 1_000_000 {
            if crate::mcp::cancel_requested() || t_start.elapsed() >= USN_TIME_LIMIT {
                capped = true;
                break;
            }
            sanity += 1;
            let mut inp = [0u8; 40];
            inp[0..8].copy_from_slice(&(start_usn as u64).to_le_bytes());
            inp[8..12].copy_from_slice(&0xFFFFFFFFu32.to_le_bytes());
            inp[12..16].copy_from_slice(&0u32.to_le_bytes());
            inp[16..24].copy_from_slice(&0u64.to_le_bytes());
            inp[24..32].copy_from_slice(&0u64.to_le_bytes());
            inp[32..40].copy_from_slice(&jid.to_le_bytes());
            let ok = unsafe {
                w::DeviceIoControl(
                    h,
                    0x000900BB, // FSCTL_READ_USN_JOURNAL
                    inp.as_mut_ptr() as *mut c_void,
                    40,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut ret,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { w::GetLastError() };
                if err == 38
                /*ERROR_HANDLE_EOF*/
                {
                    break;
                }
                let _ = writeln!(cx.err, "ff usn: read journal failed (WinError {})", err);
                break;
            }
            let nb = ret as usize;
            if nb <= 8 {
                break;
            }
            let nxt = rd_u64(&buf, 0);
            for rec in parse_usn_records(&buf, 8, nb.min(buf.len())) {
                if rec.ts as i64 >= since_ft {
                    if records.len() >= MAX_USN_RECORDS {
                        capped = true;
                        break;
                    }
                    records.push(rec);
                }
            }
            if capped || (nxt as i64) <= start_usn {
                break;
            }
            start_usn = nxt as i64;
        }
        if start_usn < next_usn && sanity >= 1_000_000 {
            capped = true;
        }

        let mut mapping: Option<HashMap<u64, (u64, String)>> = None;
        let mut mft_capped = false;
        if !a.flag("no_paths") && !records.is_empty() {
            let mut m: HashMap<u64, (u64, String)> = HashMap::new();
            let mut start_ref: u64 = 0;
            let mut ok_all = true;
            loop {
                if crate::mcp::cancel_requested()
                    || t_start.elapsed() >= USN_TIME_LIMIT
                    || m.len() >= MAX_MFT_ENTRIES
                {
                    mft_capped = true;
                    break;
                }
                let mut inp = [0u8; 24];
                inp[0..8].copy_from_slice(&start_ref.to_le_bytes());
                inp[8..16].copy_from_slice(&0u64.to_le_bytes());
                inp[16..24].copy_from_slice(&0xFFFFFFFFFFFFFFFFu64.to_le_bytes());
                let ok = unsafe {
                    w::DeviceIoControl(
                        h,
                        0x000900B3, // FSCTL_ENUM_USN_DATA
                        inp.as_mut_ptr() as *mut c_void,
                        24,
                        buf.as_mut_ptr() as *mut c_void,
                        buf.len() as u32,
                        &mut ret,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    let err = unsafe { w::GetLastError() };
                    if err == 38
                    /*ERROR_HANDLE_EOF*/
                    {
                        break;
                    }
                    let _ = writeln!(
                        cx.err,
                        "ff usn: enum MFT failed (WinError {}); use --no-paths",
                        err
                    );
                    ok_all = false;
                    break;
                }
                let nb = ret as usize;
                if nb <= 8 {
                    break;
                }
                let nxt = rd_u64(&buf, 0);
                for rec in parse_usn_records(&buf, 8, nb.min(buf.len())) {
                    if m.len() >= MAX_MFT_ENTRIES {
                        mft_capped = true;
                        break;
                    }
                    m.insert(rec.frn, (rec.par, rec.name));
                }
                if mft_capped || nxt == 0 || nxt == start_ref {
                    break;
                }
                start_ref = nxt;
            }
            if ok_all && !mft_capped {
                mapping = Some(m);
            } else if mft_capped {
                let _ = writeln!(
                    cx.err,
                    "[ff usn: path mapping capped at {} MFT entries; paths omitted (use --no-paths or a narrower time range)]",
                    MAX_MFT_ENTRIES
                );
            }
        }
        unsafe {
            w::CloseHandle(h);
        }

        let resolve = |r: u64| -> Option<String> {
            let m = mapping.as_ref()?;
            let mut parts: Vec<String> = Vec::new();
            let mut cur = r;
            let mut seen: HashSet<u64> = HashSet::new();
            while parts.len() < 96 && !seen.contains(&cur) {
                seen.insert(cur);
                let (par, name) = m.get(&cur)?;
                if *par == cur || (cur & 0xFFFFFFFFFFFF) == 5 {
                    parts.push(name.clone());
                    break;
                }
                parts.push(name.clone());
                cur = *par;
            }
            parts.reverse();
            if parts.is_empty() {
                return None;
            }
            let joined: Vec<String> = parts
                .into_iter()
                .filter(|p| p != "." && !p.is_empty())
                .collect();
            Some(format!("{}:\\{}", drive, joined.join("\\")))
        };

        let mut rows: Vec<Value> = records
            .iter()
            .map(|r| {
                let epoch = (r.ts as f64) / 10_000_000.0 - 11644473600.0;
                let p = if mapping.is_some() {
                    resolve(r.frn).unwrap_or_default()
                } else {
                    String::new()
                };
                obj(vec![
                    ("time", vs_owned(tstr(epoch as i64))),
                    ("path", vs_owned(p)),
                    ("name", vs_owned(r.name.clone())),
                    ("reason", vs_owned(reason_str(r.reason))),
                    ("usn", jnum_i(r.usn)),
                ])
            })
            .collect();
        rows.sort_by(|x, y| {
            x.get("time")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .cmp(y.get("time").and_then(|v| v.as_str()).unwrap_or(""))
        });
        let top = a.int_nz("top", 500);
        let truncated = capped || mft_capped || (top > 0 && (records.len() as i64) > top);
        if top > 0 {
            let t = top as usize;
            if rows.len() > t {
                rows = rows[rows.len() - t..].to_vec();
            }
        }

        let summary = obj(vec![
            ("drive", vs_owned(drive.clone())),
            ("since", vs_owned(tstr(since_epoch as i64))),
            ("matched", jnum_i(records.len() as i64)),
            ("truncated", Value::Bool(truncated)),
            ("with_paths", Value::Bool(mapping.is_some())),
        ]);
        emit_rows(
            cx.out,
            a,
            &rows,
            Some(&summary),
            &["time", "path", "reason"],
            &mut |w, rows, _| {
                for r in rows {
                    let path = r.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let _ = writeln!(
                        w,
                        "{}\t{}\t{}",
                        r.get("time").and_then(|v| v.as_str()).unwrap_or(""),
                        r.get("reason").and_then(|v| v.as_str()).unwrap_or(""),
                        if path.is_empty() { name } else { path }
                    );
                }
            },
        );
        Ok(0)
    }
}
