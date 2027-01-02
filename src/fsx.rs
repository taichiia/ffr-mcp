// fsx.rs — ff write / cp / mv / rm / mkdir / touch: host-side file mutations.
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::fsops::abspath_str;
use crate::util::{jnum_u, obj, py_json, vs_owned, Args, CmdResult, Ctx};

fn emit(cx: &mut Ctx, a: &Args, v: &Value, text: &str) {
    if a.flag("json") {
        let _ = writeln!(cx.out, "{}", py_json(v));
    } else if !text.is_empty() {
        let _ = writeln!(cx.out, "{}", text);
    }
}

fn pstr(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Byte-exact search/replace (binary-safe). Returns (new data, replacements).
fn replace_bytes(data: &[u8], old: &[u8], new: &[u8], all: bool) -> (Vec<u8>, usize) {
    if old.is_empty() {
        return (data.to_vec(), 0);
    }
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    let mut i = 0usize;
    let mut count = 0usize;
    while let Some(pos) = memchr::memmem::find(&data[i..], old) {
        out.extend_from_slice(&data[i..i + pos]);
        out.extend_from_slice(new);
        count += 1;
        i += pos + old.len();
        if !all {
            break;
        }
    }
    out.extend_from_slice(&data[i..]);
    (out, count)
}

/// Canonicalize a path that may not exist yet: canonicalize the deepest existing
/// ancestor and re-append the remaining components.
fn canon_lenient(p: &Path) -> Option<PathBuf> {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(p)
    };
    let mut cur = abs;
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = fs::canonicalize(&cur) {
            let mut out = c;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return Some(out);
        }
        let name = cur.file_name()?.to_os_string();
        let par = cur.parent()?.to_path_buf();
        rest.push(name);
        cur = par;
    }
}

/// Comparison key for paths (case-insensitive on Windows).
fn norm_path(p: &Path) -> String {
    let s = p.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        s.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

/// std::fs::rename across volumes only: Windows ERROR_NOT_SAME_DEVICE(17) / Unix EXDEV(18).
fn is_cross_device(e: &std::io::Error) -> bool {
    match e.raw_os_error() {
        #[cfg(windows)]
        Some(17) => true,
        #[cfg(unix)]
        Some(18) => true,
        _ => false,
    }
}

// ------------------------------- write ------------------------------------ //
pub fn cmd_write(a: &Args, cx: &mut Ctx) -> CmdResult {
    let path_s = a.str("path");
    if path_s.is_empty() {
        return Err("ff write: missing path".to_string());
    }
    crate::fsops::reject_device_path("write", &path_s)?;
    let path = PathBuf::from(&path_s);
    let dry = a.flag("dry_run");
    let mkdirs = a.flag("mkdirs");

    // patch mode: --old OLD --new NEW [--all]
    if let Some(old_raw) = a.opt_str("old") {
        let new = a.opt_str("new").ok_or_else(|| {
            "ff write: patch mode requires --new (use --new \"\" to delete matched text explicitly)"
                .to_string()
        })?;
        if old_raw.is_empty() {
            return Err("ff write: --old must not be empty".to_string());
        }
        let old = old_raw;
        let all = a.flag("all");
        let data = fs::read(&path)
            .map_err(|e| format!("ff write: {}", crate::util::py_oserr(&e, &path_s)))?;
        let (out, count) = replace_bytes(&data, old.as_bytes(), new.as_bytes(), all);
        if !dry && count > 0 {
            crate::util::atomic_write(&path, &out)
                .map_err(|e| format!("ff write: {}", crate::util::py_oserr(&e, &path_s)))?;
        }
        let v = obj(vec![
            ("ok", Value::Bool(true)),
            ("action", vs_owned("patch".into())),
            ("path", vs_owned(abspath_str(&path_s))),
            ("replaced", jnum_u(count as u64)),
            ("bytes", jnum_u(out.len() as u64)),
            ("dry_run", Value::Bool(dry)),
        ]);
        emit(
            cx,
            a,
            &v,
            &format!(
                "patch {} ({} replacement{}, {} bytes){}",
                path_s,
                count,
                if count == 1 { "" } else { "s" },
                out.len(),
                if dry { " [dry-run]" } else { "" }
            ),
        );
        return Ok(0);
    }

    // content mode: --text / --stdin / --stdin-file
    let content: Vec<u8> = if let Some(t) = a.opt_str("text") {
        t.into_bytes()
    } else if a.flag("stdin") {
        let mut b = Vec::new();
        std::io::stdin()
            .read_to_end(&mut b)
            .map_err(|e| format!("ff write: {}", e))?;
        b
    } else if let Some(f) = a.opt_str("stdin_file") {
        crate::fsops::reject_device_path("write", &f)?;
        fs::read(&f).map_err(|e| format!("ff write: {}", crate::util::py_oserr(&e, &f)))?
    } else {
        return Err(
            "ff write: give --text TEXT, --stdin, --stdin-file FILE or --old OLD".to_string(),
        );
    };
    let append = a.flag("append");
    if !dry {
        if mkdirs {
            if let Some(par) = path.parent() {
                if !par.as_os_str().is_empty() {
                    fs::create_dir_all(par).map_err(|e| {
                        format!("ff write: {}", crate::util::py_oserr(&e, &pstr(par)))
                    })?;
                }
            }
        }
        let r = if append {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| f.write_all(&content))
        } else {
            crate::util::atomic_write(&path, &content)
        };
        r.map_err(|e| format!("ff write: {}", crate::util::py_oserr(&e, &path_s)))?;
    }
    let v = obj(vec![
        ("ok", Value::Bool(true)),
        (
            "action",
            vs_owned(if append {
                "append".into()
            } else {
                "write".into()
            }),
        ),
        ("path", vs_owned(abspath_str(&path_s))),
        ("bytes", jnum_u(content.len() as u64)),
        ("dry_run", Value::Bool(dry)),
    ]);
    emit(
        cx,
        a,
        &v,
        &format!(
            "{} {} ({} bytes){}",
            if append { "append" } else { "write" },
            path_s,
            content.len(),
            if dry { " [dry-run]" } else { "" }
        ),
    );
    Ok(0)
}

// ------------------------------- copy ------------------------------------- //
fn copy_recursive(src: &Path, dst: &Path) -> Result<u64, String> {
    let md = fs::symlink_metadata(src)
        .map_err(|e| format!("ff cp: {}", crate::util::py_oserr(&e, &pstr(src))))?;
    if md.is_dir() {
        fs::create_dir_all(dst)
            .map_err(|e| format!("ff cp: {}", crate::util::py_oserr(&e, &pstr(dst))))?;
        let mut total = 0u64;
        for ent in fs::read_dir(src)
            .map_err(|e| format!("ff cp: {}", crate::util::py_oserr(&e, &pstr(src))))?
        {
            let e = ent.map_err(|e| format!("ff cp: {}", e))?;
            let to = dst.join(e.file_name());
            total += copy_recursive(&e.path(), &to)?;
        }
        Ok(total)
    } else {
        if let Some(par) = dst.parent() {
            if !par.as_os_str().is_empty() && !par.exists() {
                fs::create_dir_all(par)
                    .map_err(|e| format!("ff cp: {}", crate::util::py_oserr(&e, &pstr(par))))?;
            }
        }
        let n = fs::copy(src, dst)
            .map_err(|e| format!("ff cp: {}", crate::util::py_oserr(&e, &pstr(src))))?;
        Ok(n)
    }
}

fn split_src_dst(paths: &[String]) -> Result<(Vec<String>, String), String> {
    if paths.len() < 2 {
        return Err("need at least SRC and DST".to_string());
    }
    let dst = paths[paths.len() - 1].clone();
    Ok((paths[..paths.len() - 1].to_vec(), dst))
}

pub fn cmd_cp(a: &Args, cx: &mut Ctx) -> CmdResult {
    let paths = a.list("paths");
    let (srcs, dst_s) = split_src_dst(&paths).map_err(|e| format!("ff cp: {}", e))?;
    crate::fsops::reject_device_path("cp", &dst_s)?;
    for s in &srcs {
        crate::fsops::reject_device_path("cp", s)?;
    }
    let rec = a.flag("recursive");
    let dry = a.flag("dry_run");
    let dst_is_dir = Path::new(&dst_s).is_dir();
    let mut items: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0u64;
    for s in &srcs {
        let sp = Path::new(s);
        let md = fs::symlink_metadata(sp)
            .map_err(|e| format!("ff cp: {}", crate::util::py_oserr(&e, s)))?;
        let target: PathBuf = if dst_is_dir {
            let name = sp
                .file_name()
                .ok_or_else(|| format!("ff cp: bad source '{}'", s))?;
            Path::new(&dst_s).join(name)
        } else {
            if srcs.len() > 1 {
                return Err("ff cp: destination is not a directory".to_string());
            }
            PathBuf::from(&dst_s)
        };
        if md.is_dir() && !rec {
            return Err(format!(
                "ff cp: '{}' is a directory (use -r / --recursive)",
                s
            ));
        }
        let t_s = pstr(&target);
        if md.is_dir() {
            // refuse copying a directory into itself (cp -r a a\b would recurse forever)
            if let (Some(sc), Some(tc)) = (fs::canonicalize(sp).ok(), canon_lenient(&target)) {
                let a_c = norm_path(&sc);
                let b_c = norm_path(&tc);
                if b_c == a_c || b_c.starts_with(&format!("{}{}", a_c, std::path::MAIN_SEPARATOR)) {
                    return Err(format!(
                        "ff cp: cannot copy a directory into itself: '{}' -> '{}'",
                        s, t_s
                    ));
                }
            }
        }
        if !dry {
            let n = copy_recursive(sp, &target)?;
            total += n;
            items.push(obj(vec![
                ("src", vs_owned(s.clone())),
                ("dst", vs_owned(t_s.clone())),
                ("bytes", jnum_u(n)),
            ]));
        } else {
            items.push(obj(vec![
                ("src", vs_owned(s.clone())),
                ("dst", vs_owned(t_s.clone())),
                ("dry_run", Value::Bool(true)),
            ]));
        }
        lines.push(format!("cp {} -> {}", s, t_s));
    }
    let v = obj(vec![
        ("ok", Value::Bool(true)),
        ("bytes", jnum_u(total)),
        ("items", Value::Array(items)),
    ]);
    emit(cx, a, &v, &lines.join("\n"));
    Ok(0)
}

// ------------------------------- move ------------------------------------- //
pub fn cmd_mv(a: &Args, cx: &mut Ctx) -> CmdResult {
    let paths = a.list("paths");
    let (srcs, dst_s) = split_src_dst(&paths).map_err(|e| format!("ff mv: {}", e))?;
    crate::fsops::reject_device_path("mv", &dst_s)?;
    for s in &srcs {
        crate::fsops::reject_device_path("mv", s)?;
    }
    let dry = a.flag("dry_run");
    let force = a.flag("force");
    let dst_is_dir = Path::new(&dst_s).is_dir();
    let mut items: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for s in &srcs {
        let sp = Path::new(s);
        let _md = fs::symlink_metadata(sp)
            .map_err(|e| format!("ff mv: {}", crate::util::py_oserr(&e, s)))?;
        let target: PathBuf = if dst_is_dir {
            let name = sp
                .file_name()
                .ok_or_else(|| format!("ff mv: bad source '{}'", s))?;
            Path::new(&dst_s).join(name)
        } else {
            if srcs.len() > 1 {
                return Err("ff mv: destination is not a directory".to_string());
            }
            PathBuf::from(&dst_s)
        };
        let t_s = pstr(&target);
        if !dry {
            if !force && fs::symlink_metadata(&target).is_ok() {
                return Err(format!(
                    "ff mv: destination exists: '{}' (use --force to overwrite)",
                    t_s
                ));
            }
            match fs::rename(sp, &target) {
                Ok(()) => {}
                Err(e) if is_cross_device(&e) => {
                    // cross-volume only: copy then delete source
                    copy_recursive(sp, &target).map_err(|e| format!("ff mv: {}", e))?;
                    let md = fs::symlink_metadata(sp).map_err(|e| format!("ff mv: {}", e))?;
                    if md.is_dir() {
                        fs::remove_dir_all(sp)
                    } else {
                        fs::remove_file(sp)
                    }
                    .map_err(|e| format!("ff mv: {}", e))?;
                }
                Err(e) => return Err(format!("ff mv: {}", crate::util::py_oserr(&e, s))),
            }
        }
        items.push(obj(vec![
            ("src", vs_owned(s.clone())),
            ("dst", vs_owned(t_s.clone())),
        ]));
        lines.push(format!("mv {} -> {}", s, t_s));
    }
    let v = obj(vec![
        ("ok", Value::Bool(true)),
        ("items", Value::Array(items)),
    ]);
    emit(cx, a, &v, &lines.join("\n"));
    Ok(0)
}

// ------------------------------- remove ----------------------------------- //
#[cfg(not(windows))]
fn trash_delete(_paths: &[String]) -> Result<(), String> {
    Err("ff rm: --trash is Windows only".to_string())
}

/// Normalize paths for `SHFileOperationW(FO_DELETE, FOF_ALLOWUNDO)`: relative
/// paths would be permanently deleted instead of moved to the Recycle Bin, and
/// `\\?\` extended prefixes are rejected by `SHFileOperationW`. Rejects wildcards.
fn prepare_trash_paths(paths: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let stripped = if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{}", rest)
        } else if let Some(rest) = p.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            p.clone()
        };
        if stripped.contains('*') || stripped.contains('?') {
            return Err(format!(
                "ff rm: --trash does not allow wildcard characters in '{}'",
                p
            ));
        }
        let abs = abspath_str(&stripped);
        let clean = if let Some(rest) = abs.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{}", rest)
        } else if let Some(rest) = abs.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            abs
        };
        if clean.contains('*') || clean.contains('?') {
            return Err(format!(
                "ff rm: --trash does not allow wildcard characters in '{}'",
                p
            ));
        }
        out.push(clean);
    }
    Ok(out)
}

#[cfg(windows)]
fn trash_delete(paths: &[String]) -> Result<(), String> {
    use std::ffi::c_void;
    #[repr(C)]
    struct ShFileOpStructW {
        hwnd: *mut c_void,
        w_func: u32,
        p_from: *const u16,
        p_to: *const u16,
        f_flags: u16,
        f_any_operations_aborted: i32,
        h_name_mappings: *mut c_void,
        lpsz_progress_title: *const u16,
    }
    #[repr(C)]
    struct ShQueryRbInfo {
        cb_size: u32,
        size: i64,
        num_items: i64,
    }
    #[link(name = "shell32")]
    extern "system" {
        fn SHFileOperationW(p: *mut ShFileOpStructW) -> i32;
        fn SHQueryRecycleBinW(root: *const u16, info: *mut ShQueryRbInfo) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumePathNameW(file: *const u16, vol: *mut u16, cch: u32) -> i32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    let abs_paths = prepare_trash_paths(paths)?;
    // --trash must never silently turn into a permanent delete. Recycle Bin
    // only reliably exists on local fixed drives; reject network/removable and
    // volumes where SHQueryRecycleBinW reports the bin is unavailable.
    for abs in &abs_paths {
        use std::os::windows::ffi::OsStrExt;
        let wp: Vec<u16> = std::ffi::OsStr::new(abs)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut vol = vec![0u16; 1024];
        let okv = unsafe { GetVolumePathNameW(wp.as_ptr(), vol.as_mut_ptr(), vol.len() as u32) };
        if okv == 0 {
            let e = std::io::Error::last_os_error();
            return Err(format!("ff rm: cannot resolve volume for '{}': {}", abs, e));
        }
        let dt = unsafe { GetDriveTypeW(vol.as_ptr()) };
        if dt != 3
        /*DRIVE_FIXED*/
        {
            return Err(format!(
                "ff rm: --trash requires a local fixed drive with a Recycle Bin; '{}' is not on one (refusing permanent delete)",
                abs
            ));
        }
        let mut info = ShQueryRbInfo {
            cb_size: std::mem::size_of::<ShQueryRbInfo>() as u32,
            size: 0,
            num_items: 0,
        };
        let hr = unsafe { SHQueryRecycleBinW(vol.as_ptr(), &mut info) };
        if hr < 0 {
            return Err(format!(
                "ff rm: Recycle Bin unavailable for '{}' (HRESULT 0x{:08x}); refusing --trash",
                abs, hr as u32
            ));
        }
    }
    let mut wide: Vec<u16> = Vec::new();
    for abs in &abs_paths {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = std::ffi::OsStr::new(abs).encode_wide().collect();
        wide.extend_from_slice(&w);
        wide.push(0);
    }
    wide.push(0);
    let mut op = ShFileOpStructW {
        hwnd: std::ptr::null_mut(),
        w_func: 3, // FO_DELETE
        p_from: wide.as_ptr(),
        p_to: std::ptr::null(),
        f_flags: 0x0040 | 0x0010 | 0x0004 | 0x0400, // ALLOWUNDO | NOCONFIRMATION | SILENT | NOERRORUI
        f_any_operations_aborted: 0,
        h_name_mappings: std::ptr::null_mut(),
        lpsz_progress_title: std::ptr::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 {
        return Err(format!(
            "ff rm: recycle bin operation failed (SHFileOperation rc={})",
            rc
        ));
    }
    if op.f_any_operations_aborted != 0 {
        return Err("ff rm: recycle bin operation aborted".to_string());
    }
    Ok(())
}

pub fn cmd_rm(a: &Args, cx: &mut Ctx) -> CmdResult {
    let paths = a.list("paths");
    if paths.is_empty() {
        return Err("ff rm: missing path".to_string());
    }
    let rec = a.flag("recursive");
    let dry = a.flag("dry_run");
    let trash = a.flag("trash");
    let mut lines: Vec<String> = Vec::new();
    if trash && !dry {
        // keep the same rule as permanent delete: non-recursive refuses directories
        for p in &paths {
            let md = fs::symlink_metadata(p)
                .map_err(|e| format!("ff rm: {}", crate::util::py_oserr(&e, p)))?;
            if md.is_dir() && !rec {
                return Err(format!("ff rm: '{}' is a directory (use -r)", p));
            }
        }
        trash_delete(&paths)?;
        for p in &paths {
            lines.push(format!("rm (trash) {}", p));
        }
    } else {
        for p in &paths {
            let pp = Path::new(p);
            let md = fs::symlink_metadata(pp)
                .map_err(|e| format!("ff rm: {}", crate::util::py_oserr(&e, p)))?;
            if md.is_dir() {
                if !rec {
                    return Err(format!("ff rm: '{}' is a directory (use -r)", p));
                }
                if !dry {
                    fs::remove_dir_all(pp)
                        .map_err(|e| format!("ff rm: {}", crate::util::py_oserr(&e, p)))?;
                }
            } else if !dry {
                fs::remove_file(pp)
                    .map_err(|e| format!("ff rm: {}", crate::util::py_oserr(&e, p)))?;
            }
            lines.push(format!("rm {}{}", p, if dry { " [dry-run]" } else { "" }));
        }
    }
    let v = obj(vec![
        ("ok", Value::Bool(true)),
        (
            "removed",
            Value::Array(paths.iter().map(|p| vs_owned(abspath_str(p))).collect()),
        ),
        ("dry_run", Value::Bool(dry)),
    ]);
    emit(cx, a, &v, &lines.join("\n"));
    Ok(0)
}

// ------------------------------- mkdir / touch ---------------------------- //
pub fn cmd_mkdir(a: &Args, cx: &mut Ctx) -> CmdResult {
    let paths = a.list("paths");
    if paths.is_empty() {
        return Err("ff mkdir: missing path".to_string());
    }
    let parents = a.flag("parents");
    let dry = a.flag("dry_run");
    let mut lines = Vec::new();
    for p in &paths {
        if !dry {
            let r = if parents {
                fs::create_dir_all(p)
            } else {
                fs::create_dir(p)
            };
            r.map_err(|e| format!("ff mkdir: {}", crate::util::py_oserr(&e, p)))?;
        }
        lines.push(format!(
            "mkdir {}{}",
            p,
            if dry { " [dry-run]" } else { "" }
        ));
    }
    let v = obj(vec![
        ("ok", Value::Bool(true)),
        (
            "created",
            Value::Array(paths.iter().map(|p| vs_owned(abspath_str(p))).collect()),
        ),
    ]);
    emit(cx, a, &v, &lines.join("\n"));
    Ok(0)
}

pub fn cmd_touch(a: &Args, cx: &mut Ctx) -> CmdResult {
    let paths = a.list("paths");
    if paths.is_empty() {
        return Err("ff touch: missing path".to_string());
    }
    let mut lines = Vec::new();
    for p in &paths {
        crate::fsops::reject_device_path("touch", p)?;
        let pp = Path::new(p);
        match fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(pp)
        {
            Ok(f) => {
                let _ = f.set_modified(SystemTime::now());
            }
            Err(e) => return Err(format!("ff touch: {}", crate::util::py_oserr(&e, p))),
        }
        lines.push(format!("touch {}", p));
    }
    let v = obj(vec![
        ("ok", Value::Bool(true)),
        (
            "touched",
            Value::Array(paths.iter().map(|p| vs_owned(abspath_str(p))).collect()),
        ),
    ]);
    emit(cx, a, &v, &lines.join("\n"));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_trash_paths_normalizes_and_rejects_wildcards() {
        let out = prepare_trash_paths(&["relative_file.txt".to_string()]).unwrap();
        assert_eq!(out.len(), 1);
        assert!(Path::new(&out[0]).is_absolute(), "got {}", out[0]);
        #[cfg(windows)]
        {
            let stripped = prepare_trash_paths(&[r"\\?\C:\Temp\foo.txt".to_string()]).unwrap();
            assert_eq!(stripped[0], r"C:\Temp\foo.txt");
            let unc = prepare_trash_paths(&[r"\\?\UNC\server\share\foo.txt".to_string()]).unwrap();
            assert_eq!(unc[0], r"\\server\share\foo.txt");
        }
        assert!(prepare_trash_paths(&["*.txt".to_string()]).is_err());
        assert!(prepare_trash_paths(&["a?.txt".to_string()]).is_err());
    }
}
