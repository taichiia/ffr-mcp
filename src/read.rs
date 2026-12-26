// read.rs — cmd_read (head / tail / start+lines / all, numbering)
use std::collections::VecDeque;
use std::fs;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::util::{py_oserr, read_line_bounded, Args, CmdResult, Ctx};

const LINE_LIMIT: usize = 4 * 1024 * 1024;
const TAIL_CHUNK_START: usize = 64 * 1024;
const TAIL_WINDOW_MAX: usize = 8 * 1024 * 1024;

fn split_lines_ref(text: &str) -> Vec<&str> {
    // close to Python str.splitlines() for \n / \r\n (and lone \r) input
    let mut out: Vec<&str> = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\n' || c == b'\r' {
            out.push(&text[start..i]);
            if c == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        out.push(&text[start..]);
    }
    out
}

fn line_string(raw: &[u8], truncated: bool) -> String {
    let mut end = raw.len();
    while end > 0 && (raw[end - 1] == b'\n' || raw[end - 1] == b'\r') {
        end -= 1;
    }
    let mut s = String::from_utf8_lossy(&raw[..end]).into_owned();
    if truncated {
        s.push_str(" ...[line truncated]");
    }
    s
}

fn next_line(br: &mut BufReader<fs::File>, raw: &mut Vec<u8>) -> Option<String> {
    if crate::mcp::cancel_requested() {
        return None;
    }
    match read_line_bounded(br, raw, LINE_LIMIT) {
        Ok((0, _)) | Err(_) => None,
        Ok((_, truncated)) => Some(line_string(raw, truncated)),
    }
}

fn emit_tail_line(out: &mut dyn std::io::Write, s: &str, number: bool) {
    if number {
        let _ = writeln!(out, "-\t{}", s);
    } else {
        let _ = writeln!(out, "{}", s);
    }
}

fn tail_large(p: &Path, path_s: &str, tailn: usize, number: bool, cx: &mut Ctx) -> CmdResult {
    let size = match fs::metadata(p) {
        Ok(m) => m.len() as usize,
        Err(e) => return Err(format!("ff read: {}", py_oserr(&e, path_s))),
    };
    let mut f = match fs::File::open(p) {
        Ok(f) => f,
        Err(e) => return Err(format!("ff read: {}", py_oserr(&e, path_s))),
    };
    // fast path: scan backwards in chunks that never exceed TAIL_WINDOW_MAX.
    let mut chunk = std::cmp::min(
        size,
        std::cmp::max(TAIL_CHUNK_START, tailn.saturating_mul(128)),
    );
    let mut found: Option<(String, usize)> = None;
    loop {
        if crate::mcp::cancel_requested() {
            return Ok(1);
        }
        if let Err(e) = f.seek(SeekFrom::Start(size.saturating_sub(chunk) as u64)) {
            return Err(format!("ff read: {}", py_oserr(&e, path_s)));
        }
        let mut buf = vec![0u8; chunk];
        if let Err(e) = f.read_exact(&mut buf) {
            return Err(format!("ff read: {}", py_oserr(&e, path_s)));
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let mut lines: Vec<String> = split_lines_ref(&text)
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        if chunk == size {
            found = Some((lines.join("\n"), chunk));
            break;
        }
        // The first line in the window is usually partial; it only counts as a
        // complete line when the window starts at byte 0.
        let complete = lines.len().saturating_sub(1);
        if complete >= tailn || chunk >= TAIL_WINDOW_MAX {
            // Keep the last tailn complete lines (drop the partial first one).
            if !lines.is_empty() {
                lines.remove(0);
            }
            found = Some((lines.join("\n"), chunk));
            break;
        }
        let next = chunk.saturating_mul(2).min(TAIL_WINDOW_MAX).min(size);
        if next == chunk {
            break;
        }
        chunk = next;
    }
    if let Some((joined, used)) = found {
        let lines: Vec<&str> = split_lines_ref(&joined);
        let enough = used == size
            || lines.len() >= tailn
            || crate::mcp::cancel_requested()
            || used >= TAIL_WINDOW_MAX;
        if enough && !crate::mcp::cancel_requested() {
            // If the window did not reach byte 0, it may still contain a partial
            // first line; when enough complete lines exist we already dropped it.
            // If the file is smaller than the requested line count within a capped
            // window, fall through to the forward pass below.
            if used == size {
                let take = std::cmp::min(tailn, lines.len());
                let out = &mut *cx.out;
                for s in &lines[lines.len() - take..] {
                    emit_tail_line(out, s, number);
                }
                return Ok(0);
            }
            if lines.len() >= tailn {
                let take = std::cmp::min(tailn, lines.len());
                let out = &mut *cx.out;
                for s in &lines[lines.len() - take..] {
                    emit_tail_line(out, s, number);
                }
                return Ok(0);
            }
        }
    }
    if crate::mcp::cancel_requested() {
        return Ok(1);
    }
    // Fallback: forward streaming pass with bounded per-line buffers; retains
    // only the last `tailn` lines (memory proportional to requested output).
    drop(f);
    let f = match fs::File::open(p) {
        Ok(f) => f,
        Err(e) => return Err(format!("ff read: {}", py_oserr(&e, path_s))),
    };
    let mut br = BufReader::with_capacity(1 << 16, f);
    let mut raw: Vec<u8> = Vec::new();
    let mut buf: VecDeque<String> = VecDeque::new();
    while let Some(s) = next_line(&mut br, &mut raw) {
        if tailn == 0 {
            continue;
        }
        if buf.len() == tailn {
            buf.pop_front();
        }
        buf.push_back(s);
    }
    let out = &mut *cx.out;
    for s in buf.iter() {
        emit_tail_line(out, s, number);
    }
    Ok(0)
}

pub fn cmd_read(a: &Args, cx: &mut Ctx) -> CmdResult {
    let path = a.str("path");
    crate::fsops::reject_device_path("read", &path)?;
    let p = Path::new(&path);
    let number = a.flag("number");
    let all = a.flag("all");
    // Python ff.py tests argparse values by truthiness (0 == not given)
    let head = a.opt_i("head");
    let tail = a.opt_i("tail").filter(|&n| n != 0);
    let start = a.opt_i("start").filter(|&n| n != 0);
    let lines_n = a.opt_i("lines").filter(|&n| n != 0);
    for (name, v) in [
        ("--head", head),
        ("--tail", a.opt_i("tail")),
        ("--start", a.opt_i("start")),
        ("--lines", a.opt_i("lines")),
    ] {
        if let Some(n) = v {
            if n < 0 {
                return Err(format!("ff read: {} must be >= 0 (got {})", name, n));
            }
        }
    }

    // big-file tail: seek from the end (same logic as ff.py) with bounded windows
    if let Some(tailn) = tail {
        if !all {
            let size = match fs::metadata(p) {
                Ok(m) => m.len() as usize,
                Err(e) => return Err(format!("ff read: {}", py_oserr(&e, &path))),
            };
            if size > 1_048_576 {
                return tail_large(p, &path, tailn as usize, number, cx);
            }
        }
    }

    #[cfg(unix)]
    if fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false) {
        // Python open(dir) raises IsADirectoryError (EISDIR == 21 on Linux/macOS)
        return Err(format!(
            "ff read: {}",
            py_oserr(&std::io::Error::from_raw_os_error(21), &path)
        ));
    }

    let f = match fs::File::open(p) {
        Ok(f) => f,
        Err(e) => return Err(format!("ff read: {}", py_oserr(&e, &path))),
    };
    let mut br = BufReader::with_capacity(1 << 16, f);

    // stream one line at a time (rstrip "\r\n" like ff.py)
    let mut raw: Vec<u8> = Vec::new();
    let out = &mut *cx.out;

    if all {
        let mut i = 1usize;
        while let Some(s) = next_line(&mut br, &mut raw) {
            if number {
                let _ = writeln!(out, "{}\t{}", i, s);
            } else {
                let _ = writeln!(out, "{}", s);
            }
            i += 1;
        }
        return Ok(0);
    }

    if let Some(tn) = tail {
        // small file: collect all lines, keep last tn; Python ff.py leaves start_no
        // unknown here, so -n prints "-" for tail selections
        let tn = tn as usize;
        let mut buf: VecDeque<String> = VecDeque::new();
        if tn > 0 {
            while let Some(s) = next_line(&mut br, &mut raw) {
                if buf.len() == tn {
                    buf.pop_front();
                }
                buf.push_back(s);
            }
        }
        for s in buf.iter() {
            emit_tail_line(out, s, number);
        }
        return Ok(0);
    }

    if start.is_some() || lines_n.is_some() {
        let st = std::cmp::max(1, start.unwrap_or(1));
        let n = lines_n.unwrap_or(50);
        let mut idx = 0i64;
        let mut printed = 0i64;
        while let Some(s) = next_line(&mut br, &mut raw) {
            idx += 1;
            if idx < st {
                continue;
            }
            if number {
                let _ = writeln!(out, "{}\t{}", idx, s);
            } else {
                let _ = writeln!(out, "{}", s);
            }
            printed += 1;
            if printed >= n {
                break;
            }
        }
        return Ok(0);
    }

    // default / --head: stop after N lines (an explicit --head 0 prints nothing)
    let n = head.unwrap_or(50);
    if n == 0 {
        return Ok(0);
    }
    let mut idx = 0i64;
    while let Some(s) = next_line(&mut br, &mut raw) {
        idx += 1;
        if number {
            let _ = writeln!(out, "{}\t{}", idx, s);
        } else {
            let _ = writeln!(out, "{}", s);
        }
        if idx >= n {
            break;
        }
    }
    Ok(0)
}
