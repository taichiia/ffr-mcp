// winui.rs — Windows GUI helpers: ff windows (EnumWindows), ff clip (clipboard), ff screen (GDI screen grab → PNG).
use crate::util::{Args, CmdResult, Ctx};

#[cfg(not(windows))]
pub fn cmd_windows(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff windows: Windows only");
    Ok(1)
}
#[cfg(not(windows))]
pub fn cmd_clip(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff clip: Windows only");
    Ok(1)
}
#[cfg(not(windows))]
pub fn cmd_screen(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff screen: Windows only");
    Ok(1)
}

#[cfg(windows)]
pub fn cmd_windows(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp2::cmd_windows(a, cx)
}
#[cfg(windows)]
pub fn cmd_clip(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp2::cmd_clip(a, cx)
}
#[cfg(windows)]
pub fn cmd_screen(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp2::cmd_screen(a, cx)
}

#[cfg(windows)]
pub mod imp2 {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::c_void;

    use crate::util::{jnum_u, obj, py_json, vs_owned};
    use serde_json::Value;

    type HWND = *mut c_void;
    type HANDLE = *mut c_void;

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(cb: extern "system" fn(HWND, isize) -> i32, lparam: isize) -> i32;
        fn IsWindowVisible(h: HWND) -> i32;
        fn GetWindowTextLengthW(h: HWND) -> i32;
        fn GetWindowTextW(h: HWND, buf: *mut u16, max: i32) -> i32;
        fn GetClassNameW(h: HWND, buf: *mut u16, max: i32) -> i32;
        fn GetWindowThreadProcessId(h: HWND, pid: *mut u32) -> u32;
        fn GetForegroundWindow() -> HWND;
        fn GetWindowRect(h: HWND, r: *mut RECT) -> i32;
        fn SendMessageTimeoutW(
            h: HWND,
            msg: u32,
            wparam: usize,
            lparam: isize,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[derive(Clone)]
    struct WinInfo {
        hwnd: usize,
        pid: u32,
        title: String,
        class: String,
        visible: bool,
        fg: bool,
        rect: RECT,
    }

    thread_local! {
        static WINS: RefCell<Vec<WinInfo>> = const { RefCell::new(Vec::new()) };
    }

    extern "system" fn enum_cb(h: HWND, _l: isize) -> i32 {
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(h, &mut pid) };
        let tlen = unsafe { GetWindowTextLengthW(h) };
        let title = if tlen > 0 {
            let mut tbuf = vec![0u16; (tlen + 2) as usize];
            let tn = unsafe { GetWindowTextW(h, tbuf.as_mut_ptr(), tbuf.len() as i32) };
            String::from_utf16_lossy(&tbuf[..tn.max(0) as usize])
        } else {
            // cross-process caption fallback (GetWindowTextLength returns 0 for other-process windows)
            let mut tbuf = vec![0u16; 1024];
            let mut res: usize = 0;
            let ok = unsafe {
                SendMessageTimeoutW(
                    h,
                    0x000D, /*WM_GETTEXT*/
                    tbuf.len(),
                    tbuf.as_mut_ptr() as isize,
                    0x0002, /*SMTO_ABORTIFHUNG*/
                    80,
                    &mut res,
                )
            };
            if ok != 0 && res > 0 {
                String::from_utf16_lossy(&tbuf[..res.min(tbuf.len())])
            } else {
                String::new()
            }
        };
        let mut cbuf = vec![0u16; 256];
        let cn = unsafe { GetClassNameW(h, cbuf.as_mut_ptr(), 256) };
        let class = String::from_utf16_lossy(&cbuf[..cn.max(0) as usize]);
        let mut rc = RECT::default();
        unsafe { GetWindowRect(h, &mut rc) };
        let vis = unsafe { IsWindowVisible(h) } != 0;
        let fg = unsafe { GetForegroundWindow() } == h;
        WINS.with(|w| {
            w.borrow_mut().push(WinInfo {
                hwnd: h as usize,
                pid,
                title,
                class,
                visible: vis,
                fg,
                rect: rc,
            })
        });
        1
    }

    fn proc_name_cached(cache: &mut std::collections::HashMap<u32, String>, pid: u32) -> String {
        if let Some(s) = cache.get(&pid) {
            return s.clone();
        }
        let s = proc_name(pid);
        cache.insert(pid, s.clone());
        s
    }

    fn proc_name(pid: u32) -> String {
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> HANDLE;
            fn QueryFullProcessImageNameW(
                h: HANDLE,
                flags: u32,
                buf: *mut u16,
                size: *mut u32,
            ) -> i32;
            fn CloseHandle(h: HANDLE) -> i32;
        }
        unsafe {
            let h = OpenProcess(0x1000, 0, pid);
            if h.is_null() {
                return String::new();
            }
            let mut b = vec![0u16; 1024];
            let mut sz = b.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, b.as_mut_ptr(), &mut sz);
            CloseHandle(h);
            if ok == 0 {
                return String::new();
            }
            let s = String::from_utf16_lossy(&b[..sz as usize]);
            s.rsplit('\\').next().unwrap_or("").to_string()
        }
    }

    pub fn cmd_windows(a: &Args, cx: &mut Ctx) -> CmdResult {
        WINS.with(|w| w.borrow_mut().clear());
        unsafe { EnumWindows(enum_cb, 0) };
        let all = a.flag("all");
        let flt = a.str("filter").to_lowercase();
        let json = a.flag("json");
        let mut rows: Vec<WinInfo> = Vec::new();
        WINS.with(|w| {
            for x in w.borrow().iter() {
                if !all && !x.visible {
                    continue;
                }
                if !flt.is_empty()
                    && !x.title.to_lowercase().contains(&flt)
                    && !x.class.to_lowercase().contains(&flt)
                {
                    continue;
                }
                rows.push(x.clone());
            }
        });
        let mut pcache: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        if json {
            let items: Vec<Value> = rows
                .iter()
                .map(|x| {
                    obj(vec![
                        ("hwnd", vs_owned(format!("0x{:x}", x.hwnd))),
                        ("pid", jnum_u(x.pid as u64)),
                        ("proc", vs_owned(proc_name_cached(&mut pcache, x.pid))),
                        ("title", vs_owned(x.title.clone())),
                        ("class", vs_owned(x.class.clone())),
                        ("visible", Value::Bool(x.visible)),
                        ("fg", Value::Bool(x.fg)),
                        (
                            "rect",
                            Value::Array(vec![
                                jnum_u(x.rect.left as i64 as u64),
                                jnum_u(x.rect.top as i64 as u64),
                                jnum_u(x.rect.right as i64 as u64),
                                jnum_u(x.rect.bottom as i64 as u64),
                            ]),
                        ),
                    ])
                })
                .collect();
            let v = obj(vec![("items", Value::Array(items))]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            let _ = writeln!(cx.out, "hwnd\tpid\tproc\tfg\ttitle");
            for x in &rows {
                let _ = writeln!(
                    cx.out,
                    "0x{:x}\t{}\t{}\t{}\t{}",
                    x.hwnd,
                    x.pid,
                    proc_name_cached(&mut pcache, x.pid),
                    if x.fg { "*" } else { "" },
                    x.title
                );
            }
        }
        let _ = a;
        Ok(0)
    }

    // ---- clipboard ---- //
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(h: HWND) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(fmt: u32) -> HANDLE;
        fn SetClipboardData(fmt: u32, h: HANDLE) -> HANDLE;
        fn IsClipboardFormatAvailable(fmt: u32) -> i32;
        fn GetClipboardSequenceNumber() -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> HANDLE;
        fn GlobalLock(h: HANDLE) -> *mut c_void;
        fn GlobalUnlock(h: HANDLE) -> i32;
        fn GlobalSize(h: HANDLE) -> usize;
        fn GlobalFree(h: HANDLE) -> HANDLE;
    }

    fn open_clip_retry() -> bool {
        for _ in 0..50 {
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    /// Robust clipboard text read: prefers Win32, falls back to PowerShell
    /// Get-Clipboard (some host sessions/display-less contexts block Win32 OpenClipboard).
    fn clip_get_text() -> Option<String> {
        if open_clip_retry() {
            let mut out: Option<String> = None;
            unsafe {
                if IsClipboardFormatAvailable(13) != 0 {
                    let h = GetClipboardData(13);
                    if !h.is_null() {
                        let p = GlobalLock(h) as *const u16;
                        if !p.is_null() {
                            // bound the scan by the real HGLOBAL size: the clipboard owner
                            // is not required to NUL-terminate CF_UNICODETEXT
                            let cap = (GlobalSize(h) / 2).min(10_000_000);
                            let mut n = 0usize;
                            while n < cap && *p.add(n) != 0 {
                                n += 1;
                            }
                            out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                            GlobalUnlock(h);
                        }
                    }
                }
                CloseClipboard();
            }
            if let Some(t) = out {
                return Some(t);
            }
        }
        // PowerShell fallback
        if let Ok(o) = std::process::Command::new(crate::util::powershell_path())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Get-Clipboard -Raw",
            ])
            .output()
        {
            if o.status.success() {
                return Some(
                    String::from_utf8_lossy(&o.stdout)
                        .trim_end_matches(['\r', '\n'])
                        .to_string(),
                );
            }
        }
        None
    }

    pub fn cmd_clip(a: &Args, cx: &mut Ctx) -> CmdResult {
        if let Some(txt) = a.opt_str("set") {
            return clip_set(&txt, cx);
        }
        if let Some(f) = a.opt_str("set_file") {
            crate::fsops::reject_device_path("clip", &f)?;
            let s = std::fs::read_to_string(&f).map_err(|e| format!("ff clip: {}", e))?;
            let s = s.trim_end_matches(['\r', '\n']).to_string();
            return clip_set(&s, cx);
        }
        match clip_get_text() {
            Some(out) => {
                let _ = cx.out.write_all(out.as_bytes());
                let _ = cx.out.write_all(b"\n");
                Ok(0)
            }
            None => Err(
                "ff clip: clipboard unavailable (Win32 and PowerShell fallback both failed)"
                    .to_string(),
            ),
        }
    }

    fn clip_set(text: &str, cx: &mut Ctx) -> CmdResult {
        let mut u: Vec<u16> = text.encode_utf16().collect();
        u.push(0);
        let bytes = u.len() * 2;
        // Allocate + fill the global memory BEFORE opening/emptying the clipboard,
        // so an allocation failure leaves the existing clipboard untouched and
        // never leaks the GMEM_MOVEABLE handle.
        let h = unsafe {
            GlobalAlloc(0x0002 /*GMEM_MOVEABLE*/, bytes)
        };
        if h.is_null() {
            return Err("ff clip: GlobalAlloc failed".to_string());
        }
        let p = unsafe { GlobalLock(h) as *mut u16 };
        if p.is_null() {
            unsafe { GlobalFree(h) };
            return Err("ff clip: GlobalLock failed".to_string());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(u.as_ptr(), p, u.len());
            GlobalUnlock(h);
        }
        if !open_clip_retry() {
            unsafe { GlobalFree(h) };
            return Err("ff clip: OpenClipboard failed".to_string());
        }
        unsafe {
            if EmptyClipboard() == 0 {
                CloseClipboard();
                GlobalFree(h);
                return Err("ff clip: EmptyClipboard failed".to_string());
            }
            if SetClipboardData(13, h).is_null() {
                CloseClipboard();
                GlobalFree(h);
                return Err("ff clip: SetClipboardData failed".to_string());
            }
            CloseClipboard();
        }
        let _ = writeln!(cx.out, "clip: set {} chars", text.len());
        Ok(0)
    }

    // ---- screen → PNG (zlib stored blocks, pure Rust) ---- //
    #[link(name = "user32")]
    extern "system" {
        fn GetDC(h: HWND) -> *mut c_void;
        fn ReleaseDC(h: HWND, dc: *mut c_void) -> i32;
        fn GetSystemMetrics(i: i32) -> i32;
    }
    #[link(name = "gdi32")]
    extern "system" {
        fn CreateCompatibleDC(dc: *mut c_void) -> *mut c_void;
        fn CreateCompatibleBitmap(dc: *mut c_void, w: i32, h: i32) -> HANDLE;
        fn SelectObject(dc: *mut c_void, obj: HANDLE) -> HANDLE;
        fn BitBlt(
            ddc: *mut c_void,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            sdc: *mut c_void,
            sx: i32,
            sy: i32,
            rop: u32,
        ) -> i32;
        fn CreateDIBSection(
            dc: *mut c_void,
            bmi: *const c_void,
            usage: u32,
            bits: *mut *mut c_void,
            section: HANDLE,
            offset: u32,
        ) -> HANDLE;
        fn DeleteObject(o: HANDLE) -> i32;
        fn DeleteDC(dc: *mut c_void) -> i32;
    }

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels: i32,
        bi_y_pels: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut table = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB88320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            table[i as usize] = c;
        }
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc = table[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8);
        }
        crc ^ 0xFFFF_FFFF
    }
    fn adler32(data: &[u8]) -> u32 {
        let mut a: u32 = 1;
        let mut b: u32 = 0;
        for &x in data {
            a = (a + x as u32) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }
    fn add_chunk(out: &mut Vec<u8>, typ: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(typ);
        out.extend_from_slice(data);
        let mut c = Vec::with_capacity(4 + data.len());
        c.extend_from_slice(typ);
        c.extend_from_slice(data);
        out.extend_from_slice(&crc32(&c).to_be_bytes());
    }
    fn encode_png(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
        let mut png: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit truecolor
        add_chunk(&mut png, b"IHDR", &ihdr);
        // raw: filter byte 0 per scanline + RGB rows
        let stride = w as usize * 3;
        let mut raw: Vec<u8> = Vec::with_capacity((stride + 1) * h as usize);
        for y in 0..h as usize {
            raw.push(0);
            raw.extend_from_slice(&rgb[y * stride..(y + 1) * stride]);
        }
        // zlib stream with stored blocks
        let mut z: Vec<u8> = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 16);
        z.push(0x78);
        z.push(0x01);
        let mut i = 0usize;
        while i < raw.len() {
            let n = std::cmp::min(65535usize, raw.len() - i);
            let last = i + n >= raw.len();
            z.push(if last { 1 } else { 0 });
            z.push((n & 0xff) as u8);
            z.push((n >> 8) as u8);
            let nl = !(n as u16);
            z.push((nl & 0xff) as u8);
            z.push((nl >> 8) as u8);
            z.extend_from_slice(&raw[i..i + n]);
            i += n;
        }
        z.extend_from_slice(&adler32(&raw).to_be_bytes());
        add_chunk(&mut png, b"IDAT", &z);
        add_chunk(&mut png, b"IEND", &[]);
        png
    }

    pub fn cmd_screen(a: &Args, cx: &mut Ctx) -> CmdResult {
        let json = a.flag("json");
        // virtual screen
        let x = unsafe { GetSystemMetrics(76) }; // SM_XVIRTUALSCREEN
        let y = unsafe { GetSystemMetrics(77) };
        let w = unsafe { GetSystemMetrics(78) };
        let h = unsafe { GetSystemMetrics(79) };
        if w <= 0 || h <= 0 {
            return Err("ff screen: no screen metrics".to_string());
        }
        let out_path = a.opt_str("out").unwrap_or_else(|| {
            let ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir();
            let mut n = ns;
            loop {
                let p = dir.join(format!("ff-screen-{}.png", n));
                if !p.exists() {
                    break p.to_string_lossy().into_owned();
                }
                n = n.wrapping_add(1);
            }
        });
        let (rgb, ww, hh) = unsafe { capture(x, y, w, h)? };
        let png = encode_png(ww, hh, &rgb);
        std::fs::write(&out_path, &png).map_err(|e| format!("ff screen: {}", e))?;
        if json {
            let v = obj(vec![
                ("path", vs_owned(out_path.clone())),
                ("width", jnum_u(ww as u64)),
                ("height", jnum_u(hh as u64)),
                ("bytes", jnum_u(png.len() as u64)),
            ]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            let _ = writeln!(cx.out, "{}", out_path);
        }
        Ok(0)
    }

    unsafe fn capture(x: i32, y: i32, w: i32, h: i32) -> Result<(Vec<u8>, u32, u32), String> {
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return Err("ff screen: GetDC failed".to_string());
        }
        let mem = CreateCompatibleDC(screen);
        if mem.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen);
            return Err("ff screen: CreateCompatibleDC failed".to_string());
        }
        // top-down 32bpp DIB section: BitBlt straight into memory we can read
        let bmi = BitmapInfoHeader {
            bi_size: 40,
            bi_width: w,
            bi_height: -h,
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: 0,
            bi_size_image: 0,
            bi_x_pels: 0,
            bi_y_pels: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        };
        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(
            screen,
            &bmi as *const _ as *const c_void,
            0, /*DIB_RGB_COLORS*/
            &mut bits_ptr,
            std::ptr::null_mut(),
            0,
        );
        if bmp.is_null() || bits_ptr.is_null() {
            DeleteDC(mem);
            ReleaseDC(std::ptr::null_mut(), screen);
            return Err("ff screen: CreateDIBSection failed".to_string());
        }
        let old = SelectObject(mem, bmp);
        let ok = BitBlt(
            mem,
            0,
            0,
            w,
            h,
            screen,
            x,
            y,
            0x00CC0020 | 0x40000000, /*SRCCOPY|CAPTUREBLT*/
        );
        let mut rgb: Vec<u8> = Vec::new();
        if ok != 0 {
            let n = (w as usize) * (h as usize);
            let bits = std::slice::from_raw_parts(bits_ptr as *const u8, n * 4);
            rgb = vec![0u8; n * 3];
            for i in 0..n {
                rgb[i * 3] = bits[i * 4 + 2];
                rgb[i * 3 + 1] = bits[i * 4 + 1];
                rgb[i * 3 + 2] = bits[i * 4];
            }
        }
        SelectObject(mem, old);
        DeleteObject(bmp);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
        if ok == 0 {
            return Err("ff screen: BitBlt failed".to_string());
        }
        Ok((rgb, w as u32, h as u32))
    }
}
