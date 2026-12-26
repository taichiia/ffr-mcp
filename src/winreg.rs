// winreg.rs — ff reg: Windows registry reader (raw advapi32 FFI; no deps).
use crate::util::{Args, CmdResult, Ctx};
use serde_json::Value;

#[cfg(not(windows))]
pub fn cmd_reg(_a: &Args, cx: &mut Ctx) -> CmdResult {
    use std::io::Write;
    let _ = writeln!(cx.err, "ff reg: Windows only");
    Ok(1)
}

#[cfg(windows)]
pub fn cmd_reg(a: &Args, cx: &mut Ctx) -> CmdResult {
    imp::cmd_reg(a, cx)
}

#[cfg(windows)]
pub mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::io::Write;

    pub type HKEY = *mut c_void;
    pub type LPCWSTR = *const u16;

    #[link(name = "advapi32")]
    extern "system" {
        pub fn RegOpenKeyExW(
            hkey: HKEY,
            subkey: LPCWSTR,
            options: u32,
            sam: u32,
            out: *mut HKEY,
        ) -> i32;
        pub fn RegCloseKey(hkey: HKEY) -> i32;
        pub fn RegQueryValueExW(
            hkey: HKEY,
            name: LPCWSTR,
            reserved: *mut u32,
            ty: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        pub fn RegEnumValueW(
            hkey: HKEY,
            idx: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            ty: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        pub fn RegEnumKeyExW(
            hkey: HKEY,
            idx: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            ft: *mut c_void,
        ) -> i32;
    }

    pub const HKCR: HKEY = (0x8000_0000u32 as i32 as isize) as *mut c_void;
    pub const HKCU: HKEY = (0x8000_0001u32 as i32 as isize) as *mut c_void;
    pub const HKLM: HKEY = (0x8000_0002u32 as i32 as isize) as *mut c_void;
    pub const HKU: HKEY = (0x8000_0003u32 as i32 as isize) as *mut c_void;
    pub const HKCC: HKEY = (0x8000_0005u32 as i32 as isize) as *mut c_void;

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    pub fn from_wide(buf: &[u16]) -> String {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..n])
    }

    /// Split "HKLM\\SOFTWARE\\..." into (root key, subkey).
    pub fn parse_key(path: &str) -> Result<(HKEY, String), String> {
        let s = path.trim().trim_start_matches('\\');
        let (root, rest) = match s.find('\\') {
            Some(i) => (&s[..i], &s[i + 1..]),
            None => (s, ""),
        };
        let up = root.to_ascii_uppercase();
        let h = match up.as_str() {
            "HKLM" | "HKEY_LOCAL_MACHINE" => HKLM,
            "HKCU" | "HKEY_CURRENT_USER" => HKCU,
            "HKCR" | "HKEY_CLASSES_ROOT" => HKCR,
            "HKU" | "HKEY_USERS" => HKU,
            "HKCC" | "HKEY_CURRENT_CONFIG" => HKCC,
            _ => {
                return Err(format!(
                    "unknown registry root '{}' (use HKLM/HKCU/HKCR/HKU/HKCC)",
                    root
                ))
            }
        };
        Ok((h, rest.to_string()))
    }

    pub fn open_key(path: &str) -> Result<HKEY, String> {
        let (h, sub) = parse_key(path)?;
        let w = wide(&sub);
        let mut out: HKEY = std::ptr::null_mut();
        let rc = unsafe {
            RegOpenKeyExW(h, w.as_ptr(), 0, 0x20019 /* READ */, &mut out)
        };
        if rc != 0 {
            return Err(format!("ff reg: cannot open '{}' (winerror {})", path, rc));
        }
        Ok(out)
    }

    pub fn close_key(h: HKEY) {
        unsafe { RegCloseKey(h) };
    }

    pub fn type_name(t: u32) -> &'static str {
        match t {
            0 => "REG_NONE",
            1 => "REG_SZ",
            2 => "REG_EXPAND_SZ",
            3 => "REG_BINARY",
            4 => "REG_DWORD",
            5 => "REG_DWORD_BIG_ENDIAN",
            6 => "REG_LINK",
            7 => "REG_MULTI_SZ",
            8 => "REG_RESOURCE_LIST",
            9 => "REG_FULL_RESOURCE_DESCRIPTOR",
            10 => "REG_RESOURCE_REQUIREMENTS_LIST",
            11 => "REG_QWORD",
            _ => "REG_UNKNOWN",
        }
    }

    pub fn fmt_data(t: u32, bytes: &[u8]) -> String {
        match t {
            1 | 2 => {
                let mut u: Vec<u16> = Vec::with_capacity(bytes.len() / 2);
                for ch in bytes.chunks_exact(2) {
                    u.push(u16::from_le_bytes([ch[0], ch[1]]));
                }
                from_wide(&u)
            }
            7 => {
                let mut u: Vec<u16> = Vec::with_capacity(bytes.len() / 2);
                for ch in bytes.chunks_exact(2) {
                    u.push(u16::from_le_bytes([ch[0], ch[1]]));
                }
                let s = String::from_utf16_lossy(&u);
                s.split('\0')
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
                    .join(" | ")
            }
            4 if bytes.len() >= 4 => format!(
                "{}",
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
            ),
            11 if bytes.len() >= 8 => format!(
                "{}",
                u64::from_le_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]
                ])
            ),
            3 | 0 => bytes
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect::<String>(),
            _ => bytes
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect::<String>(),
        }
    }

    /// Query one value of an open key. Returns (type, raw bytes).
    pub fn query_value(h: HKEY, name: &str) -> Result<(u32, Vec<u8>), String> {
        let w = wide(name);
        let mut ty: u32 = 0;
        let mut len: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(
                h,
                w.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(format!("cannot read value '{}' (winerror {})", name, rc));
        }
        let mut buf = vec![0u8; len as usize + 2];
        let mut len2 = buf.len() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                h,
                w.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut len2,
            )
        };
        if rc != 0 {
            return Err(format!("cannot read value '{}' (winerror {})", name, rc));
        }
        buf.truncate(len2 as usize);
        Ok((ty, buf))
    }

    /// Enumerate values of an open key: (name, type, raw bytes).
    pub fn enum_values(h: HKEY, max: usize) -> Vec<(String, u32, Vec<u8>)> {
        let mut out = Vec::new();
        let mut idx: u32 = 0;
        loop {
            if out.len() >= max {
                break;
            }
            let mut nbuf = vec![0u16; 512];
            let mut nlen: u32 = nbuf.len() as u32;
            let mut ty: u32 = 0;
            let mut dbuf: Vec<u8> = vec![0u8; 4096];
            let mut dlen: u32 = dbuf.len() as u32;
            let rc = unsafe {
                RegEnumValueW(
                    h,
                    idx,
                    nbuf.as_mut_ptr(),
                    &mut nlen,
                    std::ptr::null_mut(),
                    &mut ty,
                    dbuf.as_mut_ptr(),
                    &mut dlen,
                )
            };
            if rc == 234 {
                // ERROR_MORE_DATA: retry with the returned size
                dbuf = vec![0u8; dlen as usize + 2];
                dlen = dbuf.len() as u32;
                nlen = nbuf.len() as u32;
                let rc2 = unsafe {
                    RegEnumValueW(
                        h,
                        idx,
                        nbuf.as_mut_ptr(),
                        &mut nlen,
                        std::ptr::null_mut(),
                        &mut ty,
                        dbuf.as_mut_ptr(),
                        &mut dlen,
                    )
                };
                if rc2 != 0 {
                    idx += 1;
                    continue;
                }
            } else if rc != 0 {
                break; // ERROR_NO_MORE_ITEMS (259) or other
            }
            dbuf.truncate(dlen as usize);
            out.push((from_wide(&nbuf[..nlen as usize]), ty, dbuf));
            idx += 1;
        }
        out
    }

    /// Enumerate subkey names of an open key.
    pub fn enum_subkeys(h: HKEY, max: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut idx: u32 = 0;
        while out.len() < max {
            let mut buf = vec![0u16; 512];
            let mut len: u32 = buf.len() as u32;
            let rc = unsafe {
                RegEnumKeyExW(
                    h,
                    idx,
                    buf.as_mut_ptr(),
                    &mut len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
            idx += 1;
        }
        out
    }

    /// Convenience: query a string value from a path (returns None on any failure).
    pub fn get_string(path: &str, name: &str) -> Option<String> {
        let h = open_key(path).ok()?;
        let r = query_value(h, name).ok();
        close_key(h);
        match r {
            Some((ty, b)) if ty == 1 || ty == 2 => Some(fmt_data(ty, &b)),
            _ => None,
        }
    }

    pub fn cmd_reg(a: &Args, cx: &mut Ctx) -> CmdResult {
        let key = a.str("key");
        if key.is_empty() {
            return Err("ff reg: missing KEY (e.g. HKLM\\SOFTWARE\\Microsoft)".to_string());
        }
        let h = open_key(&key)?;
        let max = a.int_or("max", 500).max(1) as usize;
        let json = a.flag("json");
        if let Some(vn) = a.opt_str("value") {
            let r = query_value(h, &vn);
            close_key(h);
            let (ty, data) = r.map_err(|e| format!("ff reg: {}", e))?;
            let ds = fmt_data(ty, &data);
            if json {
                let v = crate::util::obj(vec![
                    ("key", Value::String(key.clone())),
                    ("value", Value::String(vn)),
                    ("type", Value::String(type_name(ty).into())),
                    ("data", Value::String(ds)),
                    ("bytes", Value::Number((data.len() as u64).into())),
                ]);
                let _ = writeln!(cx.out, "{}", crate::util::py_json(&v));
            } else {
                let _ = writeln!(cx.out, "{}", ds);
            }
            return Ok(0);
        }
        let vals = enum_values(h, max);
        let subs = enum_subkeys(h, max);
        close_key(h);
        if json {
            let jv: Vec<Value> = vals
                .iter()
                .map(|(n, t, d)| {
                    crate::util::obj(vec![
                        ("name", Value::String(n.clone())),
                        ("type", Value::String(type_name(*t).into())),
                        ("data", Value::String(fmt_data(*t, d))),
                    ])
                })
                .collect();
            let js: Vec<Value> = subs.iter().map(|s| Value::String(s.clone())).collect();
            let v = crate::util::obj(vec![
                ("key", Value::String(key.clone())),
                ("values", Value::Array(jv)),
                ("subkeys", Value::Array(js)),
            ]);
            let _ = writeln!(cx.out, "{}", crate::util::py_json(&v));
        } else {
            for (n, t, d) in &vals {
                let disp = if n.is_empty() {
                    "(default)".to_string()
                } else {
                    n.clone()
                };
                let _ = writeln!(
                    cx.out,
                    "value\t{}\t{}\t{}",
                    disp,
                    type_name(*t),
                    fmt_data(*t, d)
                );
            }
            for s in &subs {
                let _ = writeln!(cx.out, "subkey\t{}", s);
            }
        }
        Ok(0)
    }
}
