// read.rs — cmd_read (head / tail / start+lines / all, numbering)
// CodeRabbit setup check: temporary comment line for review-bot verification.
use std::collections::VecDeque;
use std::fs;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::util::{py_oserr, read_line_bounded, Args, CmdResult, Ctx};

const LINE_LIMIT: usize = 4 * 1024 * 1024;
const TAIL_CHUNK_START: usize = 64 * 1024;
const TAIL_WINDOW_MAX: usize = 8 * 1024 * 1024;

// Offsets just after each LF, CRLF or lone CR. Keep empty lines intact.
fn tail_line_ends(bytes: &[u8]) -> impl DoubleEndedIterator<Item = usize> + '_ {
    memchr::memchr2_iter(b'\r', b'\n', bytes)
        .filter(move |&i| !bytes[i..].starts_with(b"\r\n"))
        .map(|i| i + 1)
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

fn initial_tail_window(size: usize, tailn: usize) -> usize {
    tailn
        .saturating_mul(128)
        .clamp(TAIL_CHUNK_START, TAIL_WINDOW_MAX)
        .min(size)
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
    let mut read_at = |offset: usize, bytes: &mut [u8]| {
        f.seek(SeekFrom::Start(offset as u64))
            .and_then(|_| f.read_exact(bytes))
            .map_err(|e| format!("ff read: {}", py_oserr(&e, path_s)))
    };
    // Find the start of the requested tail, reusing one bounded window.
    let mut buf = vec![0u8; initial_tail_window(size, tailn)];
    let mut pos = size;
    let mut remaining = tailn;
    let mut window = 'search: loop {
        if crate::mcp::cancel_requested() {
            return Ok(1);
        }
        let n = pos.min(buf.len());
        let start = pos - n;
        read_at(start, &mut buf[..n])?;
        // Leave a leading LF for the preceding window in case it follows CR.
        let skip = usize::from(start > 0 && buf[0] == b'\n');
        for end in tail_line_ends(&buf[..n]).rev() {
            if end <= skip || start + end == size {
                continue;
            }
            remaining -= 1;
            if remaining == 0 {
                break 'search end..n;
            }
        }
        if start == 0 {
            break 0..n;
        }
        pos = start + skip;
    };

    // Stream forward from the selected byte, retaining at most one capped line.
    let mut raw = Vec::new();
    let mut truncated = false;
    loop {
        let bytes = &buf[window];
        let mut start = 0;
        for end in tail_line_ends(bytes).chain([bytes.len()]) {
            if end == start {
                break;
            }
            let part = &bytes[start..end];
            let keep = part.len().min(LINE_LIMIT - raw.len());
            raw.extend_from_slice(&part[..keep]);
            truncated |= keep < part.len();
            start = end;
            if pos == size || matches!(bytes[end - 1], b'\n' | b'\r') {
                if crate::mcp::cancel_requested() {
                    return Ok(1);
                }
                emit_tail_line(cx.out, &line_string(&raw, truncated), number);
                raw.clear();
                truncated = false;
            }
        }
        if pos == size {
            return Ok(0);
        }
        if crate::mcp::cancel_requested() {
            return Ok(1);
        }
        let mut n = (size - pos).min(buf.len());
        read_at(pos, &mut buf[..n])?;
        // Keep a possible CRLF together on the forward pass too.
        if pos + n < size && buf[n - 1] == b'\r' {
            n -= 1;
        }
        window = 0..n;
        pos += n;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_window_is_bounded_by_file_and_window_size() {
        assert_eq!(initial_tail_window(1024, 1), 1024);
        assert_eq!(initial_tail_window(usize::MAX, 1), TAIL_CHUNK_START);
        assert_eq!(initial_tail_window(usize::MAX, usize::MAX), TAIL_WINDOW_MAX);
    }
}
