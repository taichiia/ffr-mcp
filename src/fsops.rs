// fsops.rs — path string helpers, walking, BFS DirQueue, checkpoint state, glob matching.
use std::collections::VecDeque;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use serde_json::Value;

use crate::util::{py_json, Args};

/// os.path.abspath(): absolute path + lexical normpath (collapses "." and "..")
pub fn py_abspath(p: &str) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p));
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn abspath_str(p: &str) -> String {
    py_abspath(p).to_string_lossy().into_owned()
}

pub fn dirname_str(p: &str) -> String {
    if p.is_empty() {
        return String::new();
    }
    let path = Path::new(p);
    match path.parent() {
        Some(par) => par.to_string_lossy().into_owned(),
        None => {
            if path.has_root() {
                p.to_string()
            } else {
                String::new()
            }
        }
    }
}

pub fn basename_str(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn relpath_str(path: &str, root: &str) -> String {
    let p = Path::new(path);
    let r = Path::new(root);
    match p.strip_prefix(r) {
        Ok(rel) => {
            let s = rel.to_string_lossy().into_owned();
            if s.is_empty() {
                ".".to_string()
            } else {
                s
            }
        }
        Err(_) => path.to_string(),
    }
}

pub fn depth_rel(path: &str, root: &str) -> usize {
    let rel = relpath_str(path, root);
    if rel == "." {
        0
    } else {
        rel.matches(std::path::MAIN_SEPARATOR).count() + 1
    }
}

pub fn mtime_ns(md: &fs::Metadata) -> i64 {
    match md.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64 * 1_000_000_000 + d.subsec_nanos() as i64,
            Err(e) => {
                -(e.duration().as_secs() as i64 * 1_000_000_000
                    + e.duration().subsec_nanos() as i64)
            }
        },
        Err(_) => 0,
    }
}

pub fn mtime_secs(md: &fs::Metadata) -> i64 {
    mtime_ns(md) / 1_000_000_000
}

/// Python walk()/classify(): 'd' | 'f'; None = symlink / junction / unreadable.
pub fn classify_entry(e: &fs::DirEntry) -> Option<char> {
    let ft = e.file_type().ok()?;
    if ft.is_symlink() {
        return None;
    }
    if ft.is_dir() {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if let Ok(md) = e.metadata() {
                if md.file_attributes() & 0x400 != 0 {
                    return None; // reparse point (junction)
                }
            }
        }
        Some('d')
    } else {
        Some('f')
    }
}

/// Python walk(root, want="f") order: stack DFS, dirs pushed in readdir order, LIFO.
pub fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = match fs::read_dir(&d) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for ent in rd {
            let e = match ent {
                Ok(e) => e,
                Err(_) => continue,
            };
            match classify_entry(&e) {
                Some('d') => stack.push(e.path()),
                Some(_) => out.push(e.path()),
                None => {}
            }
        }
    }
    out
}

pub struct DirQueue {
    pub q: VecDeque<String>,
    pub deadline: Option<Instant>,
    pub done: u64,
}

impl DirQueue {
    pub fn new(root: &str, pending: Option<Vec<String>>, budget: Option<f64>) -> DirQueue {
        let q: VecDeque<String> = match pending {
            Some(p) if !p.is_empty() => p.into_iter().collect(),
            _ => {
                let mut d = VecDeque::new();
                d.push_back(root.to_string());
                d
            }
        };
        let deadline = match budget {
            Some(b) if b > 0.0 => std::time::Duration::try_from_secs_f64(b)
                .ok()
                .map(|d| Instant::now() + d),
            _ => None,
        };
        DirQueue {
            q,
            deadline,
            done: 0,
        }
    }
    pub fn next(&mut self) -> Option<String> {
        if let Some(dl) = self.deadline {
            if Instant::now() >= dl {
                return None;
            }
        }
        let d = self.q.pop_front()?;
        self.done += 1;
        Some(d)
    }
    pub fn push(&mut self, d: String) {
        self.q.push_back(d);
    }
    pub fn pending(&self) -> Vec<String> {
        self.q.iter().cloned().collect()
    }
    pub fn is_paused(&self) -> bool {
        !self.q.is_empty()
    }
}

// --------------------------------------------------------------------------- //
// checkpoint state files
// --------------------------------------------------------------------------- //
pub fn state_auto_path(cmd: &str, root: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(cmd.as_bytes());
    h.update(b"\0");
    h.update(root.as_bytes());
    let digest = h.finalize();
    let mut hex = String::new();
    for b in digest.iter() {
        hex.push_str(&format!("{:02x}", b));
    }
    let mut p = std::env::temp_dir();
    p.push(format!("ff-{}-{}.state.json", cmd, &hex[..12]));
    p.to_string_lossy().into_owned()
}

pub fn resolve_state(a: &Args, cmd: &str, root: &str) -> String {
    match a.opt_str("state") {
        Some(s) if !s.is_empty() => abspath_str(&s),
        _ => state_auto_path(cmd, root),
    }
}

pub fn load_state(path: &str, cmd: &str, root: &str) -> Option<Value> {
    let data = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&data).ok()?;
    let o = v.as_object()?;
    if o.get("v").and_then(|x| x.as_i64()) != Some(2) {
        return None;
    }
    if o.get("cmd").and_then(|x| x.as_str()) != Some(cmd) {
        return None;
    }
    if o.get("root").and_then(|x| x.as_str()) != Some(root) {
        return None;
    }
    Some(v)
}

pub fn save_state(path: &str, st: &Value) -> bool {
    let tmp = format!("{}.tmp", path);
    let body = py_json(st);
    if fs::write(&tmp, body.as_bytes()).is_err() {
        eprintln!("ff: could not save state {}", path);
        return false;
    }
    if fs::rename(&tmp, path).is_ok() {
        return true;
    }
    // Windows: rename fails when the destination exists
    let _ = fs::remove_file(path);
    if fs::rename(&tmp, path).is_ok() {
        return true;
    }
    eprintln!("ff: could not save state {}", path);
    false
}

pub fn drop_state(path: &str) {
    let _ = fs::remove_file(path);
}

// --------------------------------------------------------------------------- //
// fnmatch-style glob (name matching, index excludes)
// --------------------------------------------------------------------------- //
pub struct Glob {
    re: regex::Regex,
}

impl Glob {
    pub fn new(pat: &str, case_insensitive: bool) -> Glob {
        let mut r = String::new();
        if case_insensitive {
            r.push_str("(?is)");
        } else {
            r.push_str("(?s)");
        }
        r.push('^');
        let chars: Vec<char> = pat.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            match c {
                '*' => r.push_str(".*"),
                '?' => r.push('.'),
                '[' => {
                    let mut j = i + 1;
                    if j < chars.len() && chars[j] == '!' {
                        j += 1;
                    }
                    if j < chars.len() && chars[j] == ']' {
                        j += 1;
                    }
                    while j < chars.len() && chars[j] != ']' {
                        j += 1;
                    }
                    if j >= chars.len() {
                        r.push_str("\\[");
                    } else {
                        let mut stuff: String = chars[i + 1..j].iter().collect();
                        if stuff.starts_with('!') {
                            stuff = format!("^{}", &stuff[1..]);
                        }
                        r.push('[');
                        r.push_str(&stuff);
                        r.push(']');
                        i = j;
                    }
                }
                _ => r.push_str(&regex::escape(&c.to_string())),
            }
            i += 1;
        }
        r.push('$');
        let re = regex::Regex::new(&r).unwrap_or_else(|_| regex::Regex::new("(?s)^$").unwrap());
        Glob { re }
    }
    pub fn is_match(&self, s: &str) -> bool {
        self.re.is_match(s)
    }
}

pub fn match_name(name: &str, pat: &str) -> bool {
    Glob::new(pat, cfg!(windows)).is_match(name)
}
