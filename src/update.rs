// update.rs — self-update / update check with SHA-256 + optional Sigstore verification.
//
// Network is only touched by explicit `ff update` / `ff update --check`, or by the
// MCP server's background check on its own detached thread (after a short delay,
// at most once per 24 h, cached under %LOCALAPPDATA%\\ffr\\update.json). CLI
// startup and hot paths never do any work here.
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::util::{atomic_write, jnum_u, obj, py_json, tstr, vs, vs_owned, Args, CmdResult, Ctx};
use crate::VERSION;

pub const DEFAULT_BASE: &str = "https://github.com/taichiia/ffr-mcp/releases/latest/download/";
const SIGSTORE_IDENTITY_PREFIX: &str =
    "https://github.com/taichiia/ffr-mcp/.github/workflows/release.yml@refs/tags/";
const SIGSTORE_OIDC_ISSUER: &str = "https://token.actions.githubusercontent.com";

fn sigstore_identity_for_tag(tag: &str) -> String {
    format!("{}{}", SIGSTORE_IDENTITY_PREFIX, tag)
}
const CHECK_INTERVAL_SECS: u64 = 24 * 3600;
const BG_DELAY: Duration = Duration::from_secs(4);
const MANIFEST_MAX: u64 = 256 * 1024;
const BUNDLE_MAX: u64 = 1024 * 1024;
const MAX_EXE_SIZE: u64 = 64 * 1024 * 1024;
const LOCK_STALE_SECS: u64 = 600;

// --------------------------------------------------------------------------- //
// small helpers
// --------------------------------------------------------------------------- //
fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn env_truthy(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(s) => match s.trim().to_ascii_lowercase().as_str() {
            "" => default,
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

fn env_opt_truthy(name: &str) -> Option<bool> {
    env::var(name)
        .ok()
        .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        })
}

fn state_path() -> PathBuf {
    if let Some(s) = env::var_os("FFR_UPDATE_STATE") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    #[cfg(windows)]
    if let Some(d) = env::var_os("LOCALAPPDATA") {
        if !d.is_empty() {
            return PathBuf::from(d).join("ffr").join("update.json");
        }
    }
    if let Some(d) = env::var_os("XDG_CACHE_HOME") {
        if !d.is_empty() {
            return PathBuf::from(d).join("ffr").join("update.json");
        }
    }
    if let Some(h) = env::var_os("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h)
                .join(".cache")
                .join("ffr")
                .join("update.json");
        }
    }
    env::temp_dir().join("ffr-update.json")
}

fn lock_path_for(state: &Path) -> PathBuf {
    let mut s = state.as_os_str().to_os_string();
    s.push(".lock");
    PathBuf::from(s)
}

fn is_allowed_http_authority(authority: &str) -> bool {
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return false;
        };
        let port_ok = match tail {
            "" => true,
            t => t
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
        };
        return host == "::1" && port_ok;
    }
    let (host, port_ok) = match authority.split_once(':') {
        Some((h, p)) => (h, !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
        None => (authority, true),
    };
    port_ok && matches!(host, "127.0.0.1" | "localhost")
}

fn base_url(cli: Option<&str>) -> Result<String, String> {
    let mut u = cli
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env::var("FFR_UPDATE_BASE_URL")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE.to_string());
    if u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "ff update: base URL contains invalid whitespace/control characters: {}",
            u
        ));
    }
    let ok = if u.starts_with("https://") {
        true
    } else if let Some(rest) = u.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        is_allowed_http_authority(authority)
    } else {
        false
    };
    if !ok {
        return Err(format!(
            "ff update: base URL must be https:// (or http://localhost for testing): {}",
            u
        ));
    }
    if !u.ends_with('/') {
        u.push('/');
    }
    Ok(u)
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn parse_ver(s: &str) -> Option<Vec<u64>> {
    let t = s.trim().trim_start_matches(['v', 'V']);
    let core = t.split(['-', '+', ' ']).next().unwrap_or("");
    if core.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for part in core.split('.') {
        out.push(part.parse::<u64>().ok()?);
    }
    Some(out)
}

fn version_newer(latest: &str, current: &str) -> bool {
    match (parse_ver(latest), parse_ver(current)) {
        (Some(a), Some(b)) => {
            let n = a.len().max(b.len());
            for i in 0..n {
                let x = a.get(i).copied().unwrap_or(0);
                let y = b.get(i).copied().unwrap_or(0);
                if x != y {
                    return x > y;
                }
            }
            false
        }
        _ => false,
    }
}

// --------------------------------------------------------------------------- //
// SHA-256 (small self-contained implementation; only used by `update`)
// --------------------------------------------------------------------------- //
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buflen: usize,
    total: u64,
}

impl Sha256 {
    fn new() -> Sha256 {
        Sha256 {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buflen: 0,
            total: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buflen > 0 {
            let need = 64 - self.buflen;
            let take = need.min(data.len());
            self.buf[self.buflen..self.buflen + take].copy_from_slice(&data[..take]);
            self.buflen += take;
            data = &data[take..];
            if self.buflen == 64 {
                let b = self.buf;
                Self::compress(&mut self.state, &b);
                self.buflen = 0;
            }
        }
        while data.len() >= 64 {
            let mut b = [0u8; 64];
            b.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &b);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buflen = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total.wrapping_mul(8);
        self.buf[self.buflen] = 0x80;
        self.buflen += 1;
        if self.buflen > 56 {
            for x in &mut self.buf[self.buflen..64] {
                *x = 0;
            }
            let b = self.buf;
            Self::compress(&mut self.state, &b);
            self.buflen = 0;
        }
        for x in &mut self.buf[self.buflen..56] {
            *x = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let b = self.buf;
        Self::compress(&mut self.state, &b);
        let mut out = [0u8; 32];
        for (i, s) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&s.to_be_bytes());
        }
        out
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

pub(crate) fn sha256_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex_lower(&h.finalize())
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex_lower(&h.finalize()))
}

// --------------------------------------------------------------------------- //
// process helper (captures output, bounded time, honours MCP cancellation)
// --------------------------------------------------------------------------- //
struct CmdOut {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_capture(mut cmd: Command, timeout: Duration) -> Result<CmdOut, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("ff update: cannot run helper: {}", e))?;
    let mut so = match child.stdout.take() {
        Some(s) => s,
        None => return Err("ff update: helper stdout pipe unavailable".to_string()),
    };
    let mut se = match child.stderr.take() {
        Some(s) => s,
        None => return Err("ff update: helper stderr pipe unavailable".to_string()),
    };
    let t_out = thread::spawn(move || {
        let mut v = Vec::new();
        let mut b = [0u8; 8192];
        loop {
            match so.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if v.len() < 262144 {
                        let take = (262144 - v.len()).min(n);
                        v.extend_from_slice(&b[..take]);
                    }
                }
            }
        }
        v
    });
    let t_err = thread::spawn(move || {
        let mut v = Vec::new();
        let mut b = [0u8; 8192];
        loop {
            match se.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if v.len() < 65536 {
                        let take = (65536 - v.len()).min(n);
                        v.extend_from_slice(&b[..take]);
                    }
                }
            }
        }
        v
    });
    let start = Instant::now();
    let mut code: i32 = -1;
    let mut timed_out = false;
    let mut cancelled = false;
    loop {
        if crate::mcp::cancel_requested() {
            cancelled = true;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        match child.try_wait() {
            Ok(Some(st)) => {
                code = st.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    if cancelled {
        return Err("ff update: cancelled".to_string());
    }
    if timed_out {
        return Err("ff update: helper timed out".to_string());
    }
    Ok(CmdOut {
        code,
        stdout,
        stderr,
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let rest = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let hostport = rest.rsplit_once('@').map(|(_, r)| r).unwrap_or(rest);
    if let Some(s) = hostport.strip_prefix('[') {
        s.split(']').next().unwrap_or(hostport)
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_proxy(v: &str) -> String {
    let v = v.trim();
    if v.contains("://") {
        v.to_string()
    } else {
        format!("http://{}", v)
    }
}

/// Pick a proxy for the given URL scheme from a Windows `ProxyServer` value
/// (`host:port` or `http=host:port;https=host:port;socks=host:port`).
#[cfg_attr(not(windows), allow(dead_code))]
fn pick_proxy(server: &str, scheme: &str) -> Option<String> {
    let server = server.trim();
    if server.is_empty() {
        return None;
    }
    if !server.contains('=') {
        return Some(normalize_proxy(server));
    }
    let (mut http, mut https, mut socks) = (None, None, None);
    for part in server.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "http" => http = Some(v),
            "https" => https = Some(v),
            "socks" => socks = Some(v),
            _ => {}
        }
    }
    let chosen = if scheme == "https" {
        https.or(http)
    } else {
        http.or(https)
    };
    if let Some(v) = chosen {
        return Some(normalize_proxy(v));
    }
    socks.map(|v| {
        let v = v.trim();
        if v.contains("://") {
            v.to_string()
        } else {
            format!("socks5h://{}", v)
        }
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
fn glob_match(pat: &str, s: &str) -> bool {
    let (p, t) = (pat.as_bytes(), s.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg_attr(not(windows), allow(dead_code))]
fn proxy_override_match(host: &str, list: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    for raw in list.split(';') {
        let t = raw.trim().to_ascii_lowercase();
        if t.is_empty() {
            continue;
        }
        if t == "*" {
            return true;
        }
        if t == "<local>" {
            if !h.contains('.') {
                return true;
            }
            continue;
        }
        let bare = t.trim_start_matches('.').trim_start_matches("*.");
        if t.contains('*') || t.contains('?') {
            if glob_match(&t, &h) {
                return true;
            }
        } else if h == bare || h.ends_with(&format!(".{}", bare)) {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn proxy_env_set() -> bool {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|k| env::var_os(k).is_some_and(|v| !v.is_empty()))
}

#[cfg(windows)]
fn windows_system_proxy(host: &str) -> Option<String> {
    use crate::winreg::imp::{close_key, fmt_data, open_key, query_value};
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    let h = open_key(KEY).ok()?;
    let enable = query_value(h, "ProxyEnable").ok();
    let server = query_value(h, "ProxyServer").ok();
    let over = query_value(h, "ProxyOverride").ok();
    close_key(h);
    let (ty, b) = enable?;
    if ty != 4 || b.len() < 4 || u32::from_le_bytes([b[0], b[1], b[2], b[3]]) == 0 {
        return None;
    }
    let (ty, b) = server?;
    if ty != 1 && ty != 2 {
        return None;
    }
    let server = fmt_data(ty, &b);
    if server.trim().is_empty() {
        return None;
    }
    if let Some((ty, b)) = over {
        if ty == 1 || ty == 2 {
            let list = fmt_data(ty, &b);
            if proxy_override_match(host, &list) {
                return None;
            }
        }
    }
    pick_proxy(&server, "https")
}

fn curl_base(url: &str) -> Command {
    let curl = if cfg!(windows) {
        crate::util::sys32_path("curl.exe")
    } else {
        "curl".to_string()
    };
    let mut c = Command::new(curl);
    c.arg("-q")
        .arg("-sS")
        .arg("-L")
        .arg("--fail")
        .arg("--connect-timeout")
        .arg("5");
    if url.starts_with("https://") {
        c.args(["--proto", "=https", "--proto-redir", "=https"]);
        #[cfg(windows)]
        {
            // Best-effort revocation check avoids breaking restricted/offline networks
            // while still checking CRLs/OCSP when reachable; the binary is also
            // verified by SHA-256 (and Sigstore when available).
            c.arg("--ssl-revoke-best-effort");
            if !proxy_env_set() {
                if let Some(proxy) = windows_system_proxy(url_host(url)) {
                    c.arg("-x").arg(proxy);
                }
            }
        }
    } else {
        // http:// is only accepted for localhost test servers; keep it local.
        c.args([
            "--proto",
            "=http",
            "--proto-redir",
            "=http",
            "--noproxy",
            "*",
        ]);
    }
    c
}

fn curl_error(what: &str, url: &str, o: &CmdOut) -> String {
    let se = String::from_utf8_lossy(&o.stderr);
    format!(
        "ff update: {} failed (curl exit {}): {} ({})",
        what,
        o.code,
        se.trim(),
        url
    )
}

fn curl_fetch_bytes(url: &str, max: u64, timeout_secs: u64) -> Result<Vec<u8>, String> {
    let mut c = curl_base(url);
    c.arg("--max-time")
        .arg(timeout_secs.to_string())
        .arg("--max-filesize")
        .arg(max.to_string())
        .arg("--")
        .arg(url);
    let o = run_capture(c, Duration::from_secs(timeout_secs + 5))?;
    if o.code != 0 {
        return Err(curl_error("download of manifest", url, &o));
    }
    if o.stdout.len() as u64 > max {
        return Err("ff update: manifest too large".to_string());
    }
    Ok(o.stdout)
}

fn curl_download_file(url: &str, dest: &Path, max: u64, timeout_secs: u64) -> Result<(), String> {
    let mut c = curl_base(url);
    c.arg("--max-time")
        .arg(timeout_secs.to_string())
        .arg("--max-filesize")
        .arg(max.to_string())
        .arg("-o")
        .arg(dest)
        .arg("--")
        .arg(url);
    let o = run_capture(c, Duration::from_secs(timeout_secs + 5))?;
    if o.code != 0 {
        return Err(curl_error("download", url, &o));
    }
    Ok(())
}

// --------------------------------------------------------------------------- //
// manifest + state
// --------------------------------------------------------------------------- //
#[derive(Clone, Debug)]
struct Manifest {
    version: String,
    tag: String,
    exe_name: String,
    exe_size: u64,
    exe_sha256: String,
    sigstore: Option<String>,
    published_at: String,
    raw: Value,
}

fn parse_manifest(v: &Value) -> Result<Manifest, String> {
    let o = v
        .as_object()
        .ok_or("ff update: manifest is not an object")?;
    let version = o
        .get("version")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("ff update: manifest missing version")?
        .to_string();
    if parse_ver(&version).is_none() {
        return Err(format!(
            "ff update: manifest has invalid version '{}'",
            version
        ));
    }
    let tag = o
        .get("tag")
        .and_then(|x| x.as_str())
        .filter(|s| safe_name(s))
        .ok_or("ff update: manifest missing/invalid tag")?
        .to_string();
    if tag.strip_prefix('v') != Some(version.as_str()) {
        return Err(format!(
            "ff update: manifest tag '{}' does not match version '{}'",
            tag, version
        ));
    }
    let exe = o
        .get("exe")
        .and_then(|x| x.as_object())
        .ok_or("ff update: manifest missing exe")?;
    let exe_name = exe
        .get("name")
        .and_then(|x| x.as_str())
        .filter(|s| safe_name(s))
        .ok_or("ff update: manifest missing/invalid exe.name")?
        .to_string();
    let exe_size = exe
        .get("size")
        .and_then(|x| x.as_u64())
        .ok_or("ff update: manifest missing exe.size")?;
    if exe_size == 0 || exe_size > MAX_EXE_SIZE {
        return Err(format!(
            "ff update: manifest exe.size out of range ({})",
            exe_size
        ));
    }
    let exe_sha256 = exe
        .get("sha256")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or("ff update: manifest missing exe.sha256")?;
    if exe_sha256.len() != 64 || !exe_sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("ff update: manifest exe.sha256 is not a SHA-256 hex digest".to_string());
    }
    let sigstore = match exe.get("sigstore") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if !safe_name(s) {
                return Err("ff update: manifest exe.sigstore has an unsafe name".to_string());
            }
            Some(s.clone())
        }
        _ => return Err("ff update: manifest exe.sigstore must be a string".to_string()),
    };
    let published_at = o
        .get("published_at")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    Ok(Manifest {
        version,
        tag,
        exe_name,
        exe_size,
        exe_sha256,
        sigstore,
        published_at,
        raw: v.clone(),
    })
}

#[derive(Default, Clone, Debug)]
struct State {
    auto_update: bool,
    last_check: u64,
    latest: Option<Value>,
    last_update: Option<Value>,
    last_error: Option<String>,
}

fn load_state(path: &Path) -> State {
    let mut st = State::default();
    if let Ok(bytes) = fs::read(path) {
        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            st.auto_update = v
                .get("auto_update")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            st.last_check = v.get("last_check").and_then(|x| x.as_u64()).unwrap_or(0);
            st.latest = v.get("latest").filter(|x| !x.is_null()).cloned();
            st.last_update = v.get("last_update").filter(|x| !x.is_null()).cloned();
            st.last_error = v
                .get("last_error")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
        }
    }
    st
}

fn save_state(path: &Path, st: &State) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("ff update: cannot create {}: {}", parent.display(), e))?;
    }
    let mut pairs: Vec<(&str, Value)> = vec![
        ("auto_update", Value::Bool(st.auto_update)),
        ("last_check", Value::from(st.last_check)),
    ];
    match &st.latest {
        Some(v) => pairs.push(("latest", v.clone())),
        None => pairs.push(("latest", Value::Null)),
    }
    match &st.last_update {
        Some(v) => pairs.push(("last_update", v.clone())),
        None => pairs.push(("last_update", Value::Null)),
    }
    match &st.last_error {
        Some(e) => pairs.push(("last_error", Value::String(e.clone()))),
        None => pairs.push(("last_error", Value::Null)),
    }
    let s = serde_json::to_string(&obj(pairs)).map_err(|e| format!("ff update: {}", e))?;
    atomic_write(path, s.as_bytes())
        .map_err(|e| format!("ff update: cannot write {}: {}", path.display(), e))
}

struct Lock {
    path: PathBuf,
}

impl Lock {
    fn try_acquire(path: &Path) -> Option<Lock> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = fs::create_dir_all(parent);
        }
        for attempt in 0..2 {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(mut f) => {
                    let _ = write!(f, "{}", std::process::id());
                    return Some(Lock {
                        path: path.to_path_buf(),
                    });
                }
                Err(_) => {
                    if attempt == 0 {
                        let stale = fs::metadata(path)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .map(|d| d.as_secs() > LOCK_STALE_SECS)
                            .unwrap_or(false);
                        if stale {
                            let _ = fs::remove_file(path);
                            continue;
                        }
                    }
                    return None;
                }
            }
        }
        None
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Result<TmpDir, String> {
        let base = env::temp_dir();
        let pid = std::process::id();
        let mut nonce = now_nanos();
        for _ in 0..64 {
            let p = base.join(format!("ffr-update-{}-{}", pid, nonce));
            match fs::create_dir(&p) {
                Ok(()) => return Ok(TmpDir(p)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    nonce = nonce.wrapping_add(1);
                }
                Err(e) => {
                    return Err(format!(
                        "ff update: cannot create temp dir {}: {}",
                        p.display(),
                        e
                    ))
                }
            }
        }
        Err("ff update: cannot create unique temp dir".to_string())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// --------------------------------------------------------------------------- //
// check
// --------------------------------------------------------------------------- //
fn check_manifest(base: &str, timeout_secs: u64) -> Result<(Manifest, bool), String> {
    let url = format!("{}latest.json", base);
    let bytes = curl_fetch_bytes(&url, MANIFEST_MAX, timeout_secs)?;
    let v: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("ff update: invalid latest.json from {}: {}", url, e))?;
    let m = parse_manifest(&v)?;
    let up = version_newer(&m.version, VERSION);
    Ok((m, up))
}

fn do_check_and_store(base: &str, timeout_secs: u64) -> Result<(Manifest, bool), String> {
    let sp = state_path();
    let res = check_manifest(base, timeout_secs);
    let mut st = load_state(&sp);
    st.last_check = now_epoch();
    match res {
        Ok((m, up)) => {
            st.latest = Some(m.raw.clone());
            st.last_error = None;
            let _ = save_state(&sp, &st);
            Ok((m, up))
        }
        Err(e) => {
            st.last_error = Some(e.clone());
            let _ = save_state(&sp, &st);
            Err(e)
        }
    }
}

fn check_value(m: &Manifest, up: bool, base: &str) -> Value {
    let mut pairs: Vec<(&str, Value)> = vec![
        ("current_version", vs(VERSION)),
        ("latest_version", vs_owned(m.version.clone())),
        ("latest_tag", vs_owned(m.tag.clone())),
        ("update_available", Value::Bool(up)),
        ("size", jnum_u(m.exe_size)),
        ("sha256", vs_owned(m.exe_sha256.clone())),
        ("download_url", vs_owned(format!("{}{}", base, m.exe_name))),
    ];
    match &m.sigstore {
        Some(s) => pairs.push(("sigstore_url", vs_owned(format!("{}{}", base, s)))),
        None => pairs.push(("sigstore_url", Value::Null)),
    }
    pairs.push(("published_at", vs_owned(m.published_at.clone())));
    obj(pairs)
}

fn print_check(cx: &mut Ctx, m: &Manifest, up: bool, base: &str, as_json: bool) {
    if as_json {
        let _ = writeln!(cx.out, "{}", py_json(&check_value(m, up, base)));
    } else {
        let _ = writeln!(cx.out, "current_version\t{}", VERSION);
        let _ = writeln!(cx.out, "latest_version\t{}", m.version);
        let _ = writeln!(cx.out, "latest_tag\t{}", m.tag);
        let _ = writeln!(cx.out, "update_available\t{}", up);
        let _ = writeln!(cx.out, "size\t{}", m.exe_size);
        let _ = writeln!(cx.out, "sha256\t{}", m.exe_sha256);
        let _ = writeln!(cx.out, "url\t{}{}", base, m.exe_name);
    }
}

fn cmd_status(a: &Args, cx: &mut Ctx) -> CmdResult {
    let sp = state_path();
    let st = load_state(&sp);
    let as_json = a.flag("json");
    let auto = env_opt_truthy("FFR_AUTO_UPDATE").unwrap_or(st.auto_update);
    let latest = st.latest.as_ref().and_then(|v| parse_manifest(v).ok());
    let up = latest
        .as_ref()
        .map(|m| version_newer(&m.version, VERSION))
        .unwrap_or(false);
    if as_json {
        let mut pairs: Vec<(&str, Value)> = vec![
            ("current_version", vs(VERSION)),
            ("auto_update", Value::Bool(auto)),
            (
                "last_check",
                if st.last_check > 0 {
                    Value::from(st.last_check)
                } else {
                    Value::Null
                },
            ),
        ];
        match &latest {
            Some(m) => {
                pairs.push(("latest_version", vs_owned(m.version.clone())));
                pairs.push(("latest_tag", vs_owned(m.tag.clone())));
                pairs.push(("update_available", Value::Bool(up)));
                pairs.push(("sha256", vs_owned(m.exe_sha256.clone())));
                pairs.push(("size", jnum_u(m.exe_size)));
            }
            None => {
                pairs.push(("latest_version", Value::Null));
                pairs.push(("update_available", Value::Bool(false)));
            }
        }
        if let Some(v) = &st.last_update {
            pairs.push(("last_update", v.clone()));
        }
        if let Some(e) = &st.last_error {
            pairs.push(("last_error", vs_owned(e.clone())));
        }
        pairs.push(("state_file", vs_owned(sp.to_string_lossy().into_owned())));
        let _ = writeln!(cx.out, "{}", py_json(&obj(pairs)));
    } else {
        let _ = writeln!(cx.out, "current_version\t{}", VERSION);
        let _ = writeln!(cx.out, "auto_update\t{}", if auto { "on" } else { "off" });
        if st.last_check > 0 {
            let _ = writeln!(cx.out, "last_check\t{}", tstr(st.last_check as i64));
        } else {
            let _ = writeln!(cx.out, "last_check\tnever");
        }
        match &latest {
            Some(m) => {
                let _ = writeln!(cx.out, "latest_version\t{}", m.version);
                let _ = writeln!(cx.out, "update_available\t{}", up);
            }
            None => {
                let _ = writeln!(cx.out, "latest_version\tnone");
                let _ = writeln!(cx.out, "update_available\tfalse");
            }
        }
        if let Some(e) = &st.last_error {
            let _ = writeln!(cx.out, "last_error\t{}", e);
        }
    }
    Ok(0)
}

// --------------------------------------------------------------------------- //
// Sigstore verification + apply
// --------------------------------------------------------------------------- //
fn find_cosign() -> Option<String> {
    if let Ok(p) = env::var("FFR_COSIGN") {
        let p = p.trim().to_string();
        if !p.is_empty() && Path::new(&p).is_file() {
            return Some(p);
        }
    }
    #[cfg(windows)]
    {
        let p = crate::util::path_lookup("cosign");
        if p != "cosign" && Path::new(&p).is_file() {
            return Some(p);
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Ok(path) = env::var("PATH") {
            for dir in env::split_paths(&path) {
                let cand = dir.join("cosign");
                if cand.is_file() {
                    return Some(cand.to_string_lossy().into_owned());
                }
            }
        }
        None
    }
}

fn verify_sigstore(cosign: &str, exe: &Path, bundle: &Path, tag: &str) -> Result<(), String> {
    let mut c = Command::new(cosign);
    c.arg("verify-blob")
        .arg("--bundle")
        .arg(bundle)
        .arg("--certificate-identity")
        .arg(sigstore_identity_for_tag(tag))
        .arg("--certificate-oidc-issuer")
        .arg(SIGSTORE_OIDC_ISSUER)
        .arg(exe);
    let o = run_capture(c, Duration::from_secs(60))?;
    if o.code != 0 {
        let out = String::from_utf8_lossy(&o.stdout);
        let err = String::from_utf8_lossy(&o.stderr);
        let detail: Vec<&str> = [out.trim(), err.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if detail.is_empty() {
            return Err(format!(
                "ff update: Sigstore verification failed (cosign exited with code {})",
                o.code
            ));
        }
        return Err(format!(
            "ff update: Sigstore verification failed: {}",
            detail.join(" ")
        ));
    }
    Ok(())
}

struct ApplyResult {
    to: String,
    path: String,
    backup: String,
    sha256: String,
    sigstore: String,
    size: u64,
}

fn apply_manifest(
    m: &Manifest,
    base: &str,
    sigstore_required: bool,
    timeout_secs: u64,
) -> Result<ApplyResult, String> {
    let exe_path =
        env::current_exe().map_err(|e| format!("ff update: cannot locate running exe: {}", e))?;
    let exe_dir = exe_path
        .parent()
        .ok_or("ff update: running exe has no parent directory")?
        .to_path_buf();
    let tmp = TmpDir::new()?;
    let dl = tmp.path().join(&m.exe_name);
    let url = format!("{}{}", base, m.exe_name);
    let dl_timeout = timeout_secs.clamp(60, 300);
    curl_download_file(&url, &dl, m.exe_size, dl_timeout)?;
    let exe_name = exe_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ffr.exe".to_string());
    // Copy into an exclusively created staging file next to the running exe and
    // verify size, SHA-256, and Sigstore directly on that staging file before
    // swapping it into place (closes the verify-to-replace TOCTOU window).
    struct StagingGuard {
        path: PathBuf,
        armed: bool,
    }
    impl Drop for StagingGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
    let mut nonce = now_nanos();
    let (staging, mut sf) = loop {
        let cand = exe_dir.join(format!(
            ".{}.new-{}-{}",
            exe_name,
            std::process::id(),
            nonce
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&cand)
        {
            Ok(f) => break (cand, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                nonce = nonce.wrapping_add(1);
            }
            Err(e) => {
                return Err(format!(
                    "ff update: cannot write next to {}: {} (install under a user-writable folder or run as administrator)",
                    exe_path.display(),
                    e
                ))
            }
        }
    };
    let mut guard = StagingGuard {
        path: staging.clone(),
        armed: true,
    };
    {
        let mut src = fs::File::open(&dl)
            .map_err(|e| format!("ff update: downloaded file missing: {}", e))?;
        std::io::copy(&mut src, &mut sf).map_err(|e| {
            format!(
                "ff update: cannot write next to {}: {} (install under a user-writable folder or run as administrator)",
                exe_path.display(),
                e
            )
        })?;
        sf.sync_all()
            .map_err(|e| format!("ff update: cannot flush staging file: {}", e))?;
    }
    drop(sf);
    let got_size = fs::metadata(&staging)
        .map_err(|e| format!("ff update: staging file missing: {}", e))?
        .len();
    if got_size != m.exe_size {
        return Err(format!(
            "ff update: size mismatch (manifest {}, downloaded {})",
            m.exe_size, got_size
        ));
    }
    let got_sha =
        sha256_file(&staging).map_err(|e| format!("ff update: cannot hash download: {}", e))?;
    if !got_sha.eq_ignore_ascii_case(&m.exe_sha256) {
        return Err(format!(
            "ff update: SHA-256 mismatch (manifest {}, downloaded {})",
            m.exe_sha256, got_sha
        ));
    }
    // Optional/required Sigstore verification via an installed cosign. When
    // cosign is available, refuse a manifest that omits the Sigstore bundle
    // instead of silently downgrading to SHA-256 only.
    let cosign = find_cosign();
    let sig_state: String = match &m.sigstore {
        Some(sig_name) => match cosign {
            None => {
                if sigstore_required {
                    return Err(
                        "ff update: --sigstore requested but cosign was not found in PATH (install cosign or set FFR_COSIGN)".to_string()
                    );
                }
                "skipped (cosign not found; SHA-256 verified)".to_string()
            }
            Some(cs) => {
                let bpath = tmp.path().join(sig_name);
                let burl = format!("{}{}", base, sig_name);
                curl_download_file(&burl, &bpath, BUNDLE_MAX, dl_timeout.min(60))?;
                verify_sigstore(&cs, &staging, &bpath, &m.tag)?;
                "verified".to_string()
            }
        },
        None => {
            if sigstore_required {
                return Err(
                    "ff update: --sigstore requested but the release has no Sigstore bundle"
                        .to_string(),
                );
            }
            if cosign.is_some() {
                return Err(
                    "ff update: cosign is installed but the release manifest has no Sigstore bundle (refusing unverified update)"
                        .to_string(),
                );
            }
            "unavailable (manifest has no sigstore bundle)".to_string()
        }
    };

    let old_sha = sha256_file(&exe_path).unwrap_or_default();
    let old_tag = if old_sha.len() >= 8 {
        old_sha[..8].to_string()
    } else {
        "old".to_string()
    };
    let mut backup = exe_dir.join(format!("{}.bak-{}", exe_name, old_tag));
    if backup.exists() {
        for i in 2..1000 {
            let alt = exe_dir.join(format!("{}.bak-{}-{}", exe_name, old_tag, i));
            if !alt.exists() {
                backup = alt;
                break;
            }
        }
    }
    if let Err(e) = fs::rename(&exe_path, &backup) {
        return Err(format!(
            "ff update: cannot move current exe aside ({}): {} (a user-writable install folder or administrator rights are required)",
            exe_path.display(),
            e
        ));
    }
    if let Err(e) = fs::rename(&staging, &exe_path) {
        let _ = fs::rename(&backup, &exe_path);
        return Err(format!("ff update: cannot install new exe: {}", e));
    }
    guard.armed = false;
    Ok(ApplyResult {
        to: m.version.clone(),
        path: exe_path.to_string_lossy().into_owned(),
        backup: backup.to_string_lossy().into_owned(),
        sha256: m.exe_sha256.clone(),
        sigstore: sig_state,
        size: m.exe_size,
    })
}

// --------------------------------------------------------------------------- //
// command
// --------------------------------------------------------------------------- //
pub fn cmd_update(a: &Args, cx: &mut Ctx) -> CmdResult {
    let json_out = a.flag("json");
    if let Some(mode) = a.opt_str("auto") {
        let enable = match mode.as_str() {
            "on" => true,
            "off" => false,
            other => {
                return Err(format!(
                    "ff update: --auto expects 'on' or 'off' (got '{}')",
                    other
                ))
            }
        };
        let sp = state_path();
        let mut st = load_state(&sp);
        st.auto_update = enable;
        save_state(&sp, &st)?;
        if json_out {
            let v = obj(vec![
                ("auto_update", Value::Bool(enable)),
                ("state_file", vs_owned(sp.to_string_lossy().into_owned())),
            ]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            let _ = writeln!(cx.out, "auto_update\t{}", if enable { "on" } else { "off" });
        }
        return Ok(0);
    }
    if a.flag("status") {
        return cmd_status(a, cx);
    }
    let base = base_url(a.opt_str("base").as_deref())?;
    let timeout = a.float_or("timeout", 15.0).clamp(2.0, 120.0) as u64;
    if a.flag("check") {
        let (m, up) = do_check_and_store(&base, timeout)?;
        print_check(cx, &m, up, &base, json_out);
        return Ok(0);
    }
    let sp = state_path();
    let _lock = Lock::try_acquire(&lock_path_for(&sp)).ok_or_else(|| {
        "ff update: another update is already in progress (try again shortly)".to_string()
    })?;
    let (m, up) = do_check_and_store(&base, timeout)?;
    if !up && !a.flag("force") {
        if json_out {
            let v = obj(vec![
                ("current_version", vs(VERSION)),
                ("latest_version", vs_owned(m.version.clone())),
                ("update_available", Value::Bool(false)),
                ("updated", Value::Bool(false)),
                ("up_to_date", Value::Bool(true)),
            ]);
            let _ = writeln!(cx.out, "{}", py_json(&v));
        } else {
            let _ = writeln!(cx.out, "up to date: ff {} (latest {})", VERSION, m.version);
        }
        return Ok(0);
    }
    let res = apply_manifest(&m, &base, a.flag("sigstore"), timeout)?;
    let now = now_epoch();
    let mut st = load_state(&sp);
    st.last_update = Some(json!({
        "at": now,
        "from": VERSION,
        "to": res.to,
        "backup": res.backup,
        "sha256": res.sha256,
        "sigstore": res.sigstore,
        "ok": true,
    }));
    st.last_error = None;
    let _ = save_state(&sp, &st);
    if json_out {
        let v = obj(vec![
            ("current_version", vs(VERSION)),
            ("latest_version", vs_owned(m.version.clone())),
            ("update_available", Value::Bool(up)),
            ("updated", Value::Bool(true)),
            ("path", vs_owned(res.path.clone())),
            ("backup", vs_owned(res.backup.clone())),
            ("size", jnum_u(res.size)),
            ("sha256", vs_owned(res.sha256.clone())),
            ("sigstore", vs_owned(res.sigstore.clone())),
        ]);
        let _ = writeln!(cx.out, "{}", py_json(&v));
    } else {
        let _ = writeln!(cx.out, "updated: ff {} -> {}", VERSION, res.to);
        let _ = writeln!(cx.out, "path: {}", res.path);
        let _ = writeln!(cx.out, "backup: {}", res.backup);
        let _ = writeln!(cx.out, "size: {}", res.size);
        let _ = writeln!(cx.out, "sha256: {}", res.sha256);
        let _ = writeln!(cx.out, "sigstore: {}", res.sigstore);
    }
    Ok(0)
}

// --------------------------------------------------------------------------- //
// background check (MCP server; detached, delayed, once per 24 h)
// --------------------------------------------------------------------------- //
fn background_available(st: &State) -> (Option<Manifest>, bool) {
    let m = st.latest.as_ref().and_then(|v| parse_manifest(v).ok());
    let up = m
        .as_ref()
        .map(|x| version_newer(&x.version, VERSION))
        .unwrap_or(false);
    (m, up)
}

fn background_run() -> Result<(), String> {
    let sp = state_path();
    let _lock = match Lock::try_acquire(&lock_path_for(&sp)) {
        Some(l) => l,
        None => return Ok(()),
    };
    let mut st = load_state(&sp);
    let auto = env_opt_truthy("FFR_AUTO_UPDATE").unwrap_or(st.auto_update);
    let now = now_epoch();
    let fresh = st.last_check != 0 && now.saturating_sub(st.last_check) < CHECK_INTERVAL_SECS;
    let mut did_check = false;
    if !fresh {
        let base = base_url(None)?;
        match check_manifest(&base, 8) {
            Ok((m, _up)) => {
                st.last_check = now;
                st.latest = Some(m.raw.clone());
                st.last_error = None;
                let _ = save_state(&sp, &st);
                did_check = true;
            }
            Err(e) => {
                st.last_check = now;
                st.last_error = Some(e);
                let _ = save_state(&sp, &st);
                return Ok(());
            }
        }
    }
    let (manifest, up) = background_available(&st);
    if !up {
        return Ok(());
    }
    let m = match manifest {
        Some(m) => m,
        None => return Ok(()),
    };
    if !auto {
        if did_check {
            eprintln!(
                "ffr: update available: {} -> {} (run `ffr update`)",
                VERSION, m.version
            );
        }
        return Ok(());
    }
    let already = st
        .last_update
        .as_ref()
        .and_then(|u| u.get("sha256"))
        .and_then(|s| s.as_str())
        .map(|s| s.eq_ignore_ascii_case(&m.exe_sha256))
        .unwrap_or(false);
    if already {
        return Ok(());
    }
    let base = base_url(None)?;
    match apply_manifest(&m, &base, false, 60) {
        Ok(res) => {
            let now = now_epoch();
            st.last_check = now;
            st.last_update = Some(json!({
                "at": now,
                "from": VERSION,
                "to": res.to,
                "backup": res.backup,
                "sha256": res.sha256,
                "sigstore": res.sigstore,
                "ok": true,
                "auto": true,
            }));
            st.last_error = None;
            let _ = save_state(&sp, &st);
            eprintln!(
                "ffr: auto-updated {} -> {} (new sessions use it; backup: {})",
                VERSION, res.to, res.backup
            );
        }
        Err(e) => {
            st.last_error = Some(e);
            let _ = save_state(&sp, &st);
        }
    }
    Ok(())
}

/// Called once when the MCP server starts. Spawns a detached thread that waits
/// a few seconds before touching the network (or the state file), so server
/// startup latency and tool calls are unaffected. Opt out with
/// FFR_NO_UPDATE_CHECK=1.
pub fn start_background_check() {
    if env_truthy("FFR_NO_UPDATE_CHECK", false) {
        return;
    }
    let _ = thread::Builder::new()
        .name("ffr-update-check".into())
        .spawn(|| {
            thread::sleep(BG_DELAY);
            if env_truthy("FFR_NO_UPDATE_CHECK", false) {
                return;
            }
            let _ = background_run();
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let mut h = Sha256::new();
        for _ in 0..1000 {
            h.update(&[b'a'; 1000]);
        }
        assert_eq!(
            hex_lower(&h.finalize()),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn version_compare() {
        assert!(version_newer("1.0.1", "1.0.0-rust"));
        assert!(version_newer("v1.1.0", "1.0.9-rust"));
        assert!(!version_newer("1.0.0", "1.0.0-rust"));
        assert!(!version_newer("0.9.9", "1.0.0"));
        assert!(version_newer("1.10.0", "1.9.9"));
    }

    #[test]
    fn manifest_validation() {
        let ok = json!({
            "version": "1.0.1", "tag": "v1.0.1",
            "exe": {"name": "ffr.exe", "size": 123, "sha256": "a".repeat(64), "sigstore": "ffr.exe.sigstore.json"}
        });
        let m = parse_manifest(&ok).unwrap();
        assert_eq!(m.version, "1.0.1");
        assert_eq!(m.sigstore.as_deref(), Some("ffr.exe.sigstore.json"));
        let bad = json!({"version": "x", "tag": "v1", "exe": {"name": "ffr.exe", "size": 1, "sha256": "zz"}});
        assert!(parse_manifest(&bad).is_err());
        let bad2 = json!({"version": "1.0.1", "tag": "v1.0.1", "exe": {"name": "..\\\\evil.exe", "size": 1, "sha256": "a".repeat(64)}});
        assert!(parse_manifest(&bad2).is_err());
        let mismatch = json!({"version": "99.0.0", "tag": "v1.0.0", "exe": {"name": "ffr.exe", "size": 1, "sha256": "a".repeat(64)}});
        assert!(parse_manifest(&mismatch).is_err());
    }

    #[test]
    fn base_url_and_sigstore_identity_validation() {
        assert!(base_url(Some("https://example.com/releases")).is_ok());
        assert!(base_url(Some("http://localhost:8080/")).is_ok());
        assert!(base_url(Some("http://127.0.0.1:8080/")).is_ok());
        assert!(base_url(Some("http://[::1]:8080/")).is_ok());
        assert!(base_url(Some("http://localhost:@evil.com/")).is_err());
        assert!(base_url(Some("http://127.0.0.1:80@evil.com/")).is_err());
        assert!(base_url(Some("http://evil.com/")).is_err());
        assert!(base_url(Some("https://example.com/a\nb")).is_err());
        assert_eq!(
            sigstore_identity_for_tag("v1.0.3"),
            "https://github.com/taichiia/ffr-mcp/.github/workflows/release.yml@refs/tags/v1.0.3"
        );
    }

    #[test]
    fn proxy_helpers() {
        assert_eq!(url_host("https://github.com:443/org/repo"), "github.com");
        assert_eq!(url_host("https://[::1]:8080/x"), "::1");
        assert_eq!(
            pick_proxy("127.0.0.1:7897", "https").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            pick_proxy("http=1.1.1.1:80;https=2.2.2.2:443", "https").as_deref(),
            Some("http://2.2.2.2:443")
        );
        assert_eq!(
            pick_proxy("http=1.1.1.1:80;https=2.2.2.2:443", "http").as_deref(),
            Some("http://1.1.1.1:80")
        );
        assert_eq!(
            pick_proxy("socks=127.0.0.1:1080", "https").as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        assert!(proxy_override_match("localhost", "<local>"));
        assert!(proxy_override_match("api.github.com", "*.github.com"));
        assert!(proxy_override_match("github.com", "github.com"));
        assert!(!proxy_override_match("github.com", "*.github.com"));
        assert!(!proxy_override_match(
            "api.github.com",
            "example.com;10.0.0.0/8"
        ));
    }
}
