// read.rs — cmd_read (head / tail / start+lines / all, numbering)
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::util::{py_oserr, Args, CmdResult, Ctx};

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

fn split_lines_text(text: &str) -> Vec<String> {
    split_lines_ref(text)
        .into_iter()
        .map(|s| s.to_string())
        .collect()
}

pub fn cmd_read(a: &Args, cx: &mut Ctx) -> CmdResult {
    let path = a.str("path");
    let p = Path::new(&path);
    let number = a.flag("number");
    let all = a.flag("all");
    // Python ff.py tests argparse values by truthiness (0 == not given)
    let head = a.opt_i("head");
    let tail = a.opt_i("tail").filter(|&n| n != 0);
    let start = a.opt_i("start").filter(|&n| n != 0);
    let lines_n = a.opt_i("lines").filter(|&n| n != 0);

    // big-file tail: seek from the end (same logic as ff.py)
    if let Some(tailn) = tail {
        if !all {
            let size = match fs::metadata(p) {
                Ok(m) => m.len() as usize,
                Err(e) => return Err(format!("ff read: {}", py_oserr(&e, &path))),
            };
            if size > 1_048_576 {
                let mut f = match fs::File::open(p) {
                    Ok(f) => f,
                    Err(e) => return Err(format!("ff read: {}", py_oserr(&e, &path))),
                };
                let tailn = tailn as usize;
                // start with a small tail window (8 KiB) and grow x4 only if the
                // window does not yet cover `tailn` complete lines
                let mut chunk = std::cmp::min(size, std::cmp::max(8192, tailn * 128));
                let mut text: String;
                let mut lines: Vec<&str>;
                loop {
                    if let Err(e) = f.seek(SeekFrom::Start(size.saturating_sub(chunk) as u64)) {
                        return Err(format!("ff read: {}", py_oserr(&e, &path)));
                    }
                    let mut buf = vec![0u8; chunk];
                    if let Err(e) = f.read_exact(&mut buf) {
                        return Err(format!("ff read: {}", py_oserr(&e, &path)));
                    }
                    text = String::from_utf8_lossy(&buf).into_owned();
                    lines = split_lines_ref(&text);
                    if chunk >= size || lines.len() > tailn {
                        break;
                    }
                    chunk *= 4;
                }
                if chunk < size && !lines.is_empty() {
                    lines.remove(0); // drop partial first line
                }
                let take = std::cmp::min(tailn, lines.len());
                let out = &mut *cx.out;
                for s in &lines[lines.len() - take..] {
                    if number {
                        let _ = writeln!(out, "-\t{}", s);
                    } else {
                        let _ = writeln!(out, "{}", s);
                    }
                }
                return Ok(0);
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
    let next_line = |br: &mut BufReader<fs::File>, raw: &mut Vec<u8>| -> Option<String> {
        raw.clear();
        match br.read_until(b'\n', raw) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                let mut end = raw.len();
                while end > 0 && (raw[end - 1] == b'\n' || raw[end - 1] == b'\r') {
                    end -= 1;
                }
                Some(String::from_utf8_lossy(&raw[..end]).into_owned())
            }
        }
    };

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
        while let Some(s) = next_line(&mut br, &mut raw) {
            if buf.len() == tn {
                buf.pop_front();
            }
            buf.push_back(s);
        }
        for s in buf.iter() {
            if number {
                let _ = writeln!(out, "-\t{}", s);
            } else {
                let _ = writeln!(out, "{}", s);
            }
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
    let n = match head {
        Some(h) => h,
        None => 50,
    };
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
