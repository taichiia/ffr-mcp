// grep.rs — cmd_grep: literal (memmem) + regex (bytes regex) search, bounded reads (no mmap).
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::fsops::{py_abspath, reject_device_path, walk_files_visit};
use crate::util::{read_line_bounded, Args, CmdResult, Ctx};

const BIG: u64 = 32 * 1024 * 1024;
const LINE_LIMIT: usize = 4 * 1024 * 1024;

fn is_literal_pattern(pat: &str) -> bool {
    // same definition as Python's re.escape(p) == p (Python 3.7+ escape set)
    const SPECIALS: &str = "()[]{}?*+-|^$\\.&~# \t\n\r\x0b\x0c";
    !pat.chars().any(|c| SPECIALS.contains(c))
}

fn text_of(slice: &[u8], binary: bool) -> String {
    if binary {
        if slice.len() <= 1000 {
            slice.iter().map(|&c| c as char).collect()
        } else {
            let mut s: String = slice.iter().take(1000).map(|&c| c as char).collect();
            s.push_str("...[truncated]");
            s
        }
    } else {
        let s = String::from_utf8_lossy(slice);
        if s.chars().count() <= 1000 {
            s.into_owned()
        } else {
            let mut out: String = s.chars().take(1000).collect();
            out.push_str("...[truncated]");
            out
        }
    }
}

/// Printable excerpt around a binary match: up to 20 bytes before .. 80 bytes
/// after, non-printable bytes shown as '.' (same shape as the >32MB path).
fn bin_snippet(data: &[u8], m: usize) -> String {
    let a = m.saturating_sub(20);
    let b = std::cmp::min(data.len(), m + 80);
    data[a..b]
        .iter()
        .map(|&c| {
            if (32..127).contains(&c) {
                c as char
            } else {
                '.'
            }
        })
        .collect()
}

struct GrepState<'a> {
    out: &'a mut dyn Write,
    seen: HashSet<String>,
    count: u64,
    files_only: bool,
    max: usize,
    binary: bool,
    maxb: Option<u64>,
    skip_bin: u64,
    skip_large: u64,
    long_lines: u64,
    stop: bool,
    fatal: Option<String>,
}

fn record_row(st: &mut GrepState<'_>, path: &str, line: usize, text: String) {
    st.count += 1;
    if st.files_only {
        if st.seen.contains(path) {
            // already printed for this path
        } else {
            if st.seen.len() < 100_000 {
                st.seen.insert(path.to_string());
            }
            let _ = writeln!(st.out, "{}", path);
        }
    } else {
        let _ = writeln!(st.out, "{}:{}:{}", path, line, text);
    }
    if st.max > 0 && st.count >= st.max as u64 {
        st.stop = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn add_row(
    st: &mut GrepState<'_>,
    path: &str,
    data: &[u8],
    ls: usize,
    le_incl: usize,
    line: usize,
    binary: bool,
) {
    let mut end = le_incl;
    while end > ls && data[end - 1] == b'\r' {
        end -= 1;
    }
    let text = text_of(&data[ls..end], binary);
    record_row(st, path, line, text);
}

#[allow(clippy::too_many_arguments)]
fn grep_scan_literal(
    data: &[u8],
    needle: &[u8],
    ic: bool,
    binary: bool,
    path: &str,
    st: &mut GrepState<'_>,
) {
    let hay: Cow<[u8]> = if ic {
        Cow::Owned(data.to_ascii_lowercase())
    } else {
        Cow::Borrowed(data)
    };
    let n = data.len();
    if binary {
        // binary mode: report byte offset + printable snippet for every match
        let mut pos = 0usize;
        while pos <= n && !st.stop {
            let rel = match memchr::memmem::find(&hay[pos..], needle) {
                Some(r) => r,
                None => break,
            };
            let m = pos + rel;
            if m >= n {
                break;
            }
            record_row(st, path, m, bin_snippet(data, m));
            if st.files_only || st.stop {
                break;
            }
            pos = m + std::cmp::max(1, needle.len());
        }
        return;
    }
    let mut pos = 0usize;
    let mut nlpos = 0usize;
    let mut ln = 1usize;
    while pos <= n && !st.stop {
        let rel = match memchr::memmem::find(&hay[pos..], needle) {
            Some(r) => r,
            None => break,
        };
        let m = pos + rel;
        if m >= n {
            break;
        }
        ln += memchr::memchr_iter(b'\n', &data[nlpos..m]).count();
        let ls = memchr::memrchr(b'\n', &data[..m])
            .map(|x| x + 1)
            .unwrap_or(0);
        let le = memchr::memchr(b'\n', &data[m..])
            .map(|x| m + x)
            .unwrap_or(n);
        add_row(st, path, data, ls, le, ln, binary);
        if st.files_only || le >= n {
            break;
        }
        pos = le + 1;
        nlpos = le + 1;
        ln += 1;
    }
}

/// Extract the required leading byte-prefix of the regex from its HIR: a run of
/// single-byte ASCII literal/class items at the start of the pattern.  Returns
/// all byte variants (case alternatives) when the product is small.
fn regex_ascii_prefix_variants(pattern: &str, ic: bool) -> Option<Vec<Vec<u8>>> {
    use regex_syntax::hir::{Class, HirKind};
    let hir = regex_syntax::ParserBuilder::new()
        .case_insensitive(ic)
        .multi_line(true)
        .build()
        .parse(pattern)
        .ok()?;
    let mut items: Vec<&regex_syntax::hir::Hir> = Vec::new();
    match hir.kind() {
        HirKind::Concat(v) => items.extend(v.iter()),
        _ => items.push(&hir),
    }
    let mut bytes: Vec<Vec<u8>> = Vec::new();
    for h in items {
        match h.kind() {
            HirKind::Literal(lit) => {
                if lit.0.iter().any(|&b| b >= 0x80) {
                    break;
                }
                for &b in lit.0.iter() {
                    bytes.push(vec![b]);
                }
            }
            HirKind::Class(Class::Unicode(cu)) => {
                let mut v: Vec<u8> = Vec::new();
                for r in cu.ranges() {
                    let (s, e) = (r.start() as u32, r.end() as u32);
                    if e >= 0x80 || e - s > 2 {
                        return None;
                    }
                    for cp in s..=e {
                        v.push(cp as u8);
                    }
                }
                if v.is_empty() {
                    return None;
                }
                // lower-case alternatives first: Aho-Corasick picks a much faster
                // prefilter for this ordering (measured 10x)
                v.sort_by_key(|&b| (b.is_ascii_uppercase(), b));
                bytes.push(v);
            }
            HirKind::Class(Class::Bytes(cb)) => {
                let mut v: Vec<u8> = Vec::new();
                for r in cb.ranges() {
                    let (s, e) = (r.start(), r.end());
                    if e >= 0x80 || e - s > 2 {
                        return None;
                    }
                    for b in s..=e {
                        v.push(b);
                    }
                }
                if v.is_empty() {
                    return None;
                }
                v.sort_by_key(|&b| (b.is_ascii_uppercase(), b));
                bytes.push(v);
            }
            _ => break,
        }
    }
    if bytes.is_empty() {
        return None;
    }
    let mut total: usize = 1;
    for v in &bytes {
        total = total.saturating_mul(v.len());
    }
    if total > 64 {
        return None;
    }
    let mut out: Vec<Vec<u8>> = vec![Vec::new()];
    for v in &bytes {
        let mut next: Vec<Vec<u8>> = Vec::with_capacity(out.len() * v.len());
        for pre in &out {
            for &b in v {
                let mut w = pre.clone();
                w.push(b);
                next.push(w);
            }
        }
        out = next;
    }
    Some(out)
}

struct Prefilter {
    ac: aho_corasick::AhoCorasick,
    max_len: usize,
}

fn build_regex_prefilter(pattern: &str, ic: bool) -> Option<Prefilter> {
    let vars = regex_ascii_prefix_variants(pattern, ic)?;
    let ac = aho_corasick::AhoCorasickBuilder::new()
        .match_kind(aho_corasick::MatchKind::LeftmostFirst)
        .build(&vars)
        .ok()?;
    let max_len = vars.iter().map(|v| v.len()).max().unwrap_or(0);
    Some(Prefilter { ac, max_len })
}

fn grep_scan_regex(
    data: &[u8],
    re: &regex::bytes::Regex,
    pf: Option<&Prefilter>,
    binary: bool,
    path: &str,
    st: &mut GrepState<'_>,
) {
    let n = data.len();
    if binary {
        // binary mode: report byte offset + printable snippet for every match
        let mut pos = 0usize;
        while pos < n && !st.stop {
            let found = match pf {
                Some(pf) => {
                    let c = match pf.ac.find(&data[pos..]) {
                        Some(m) => pos + m.start(),
                        None => break,
                    };
                    re.find_at(data, c)
                }
                None => re.find_at(data, pos),
            };
            let mm = match found {
                Some(m) => m,
                None => break,
            };
            let ms = mm.start();
            record_row(st, path, ms, bin_snippet(data, ms));
            if st.files_only || st.stop {
                break;
            }
            let next = mm.end().max(ms + 1);
            if next <= pos {
                break;
            }
            pos = next;
        }
        return;
    }
    let mut pos = 0usize;
    let mut nlpos = 0usize;
    let mut ln = 1usize;
    while pos <= n && !st.stop {
        let ms = match pf {
            Some(pf) => {
                let c = match pf.ac.find(&data[pos..]) {
                    Some(m) => pos + m.start(),
                    None => break,
                };
                match re.find_at(data, c) {
                    Some(m) => m.start(),
                    None => break,
                }
            }
            None => match re.find(&data[pos..]) {
                Some(m) => pos + m.start(),
                None => break,
            },
        };
        if ms >= n {
            break;
        }
        ln += memchr::memchr_iter(b'\n', &data[nlpos..ms]).count();
        let ls = memchr::memrchr(b'\n', &data[..ms])
            .map(|x| x + 1)
            .unwrap_or(0);
        let le = memchr::memchr(b'\n', &data[ms..])
            .map(|x| ms + x)
            .unwrap_or(n);
        add_row(st, path, data, ls, le, ln, binary);
        if st.files_only || le >= n {
            break;
        }
        pos = le + 1;
        nlpos = le + 1;
        ln += 1;
    }
}

/// Parallel chunk scan for regexes with a required prefix prefilter: each thread
/// enumerates prefix candidates inside its slice and confirms via `re.find_at`,
/// then the main thread merges in order (first match per line, same semantics
/// as `grep_scan_regex`).  Returns false when it declines (small input / flags).
fn grep_scan_regex_parallel(
    data: &[u8],
    re: &regex::bytes::Regex,
    pf: &Prefilter,
    binary: bool,
    path: &str,
    st: &mut GrepState<'_>,
) -> bool {
    let n = data.len();
    if binary || st.files_only || st.max > 0 || n < 4 * 1024 * 1024 {
        return false;
    }
    let nthr = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1)
        .min(4);
    if nthr < 2 {
        return false;
    }
    let chunk = n.div_ceil(nthr);
    // A required-prefix candidate may straddle a chunk boundary. Each worker
    // therefore also reads up to max_prefix_len-1 bytes past its own end, so a
    // candidate starting just before the boundary is still seen whole.
    let overlap = pf.max_len.saturating_sub(1);
    let mut parts: Vec<Vec<usize>> = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for i in 0..nthr {
            let s0 = i * chunk;
            if s0 >= n {
                break;
            }
            let e0 = (s0 + chunk).min(n);
            let scan_end = (e0 + overlap).min(n);
            handles.push(scope.spawn(move || {
                let mut out: Vec<usize> = Vec::new();
                let mut pos = s0;
                while pos < e0 {
                    let rel = match pf.ac.find(&data[pos..scan_end]) {
                        Some(m) => m.start(),
                        None => break,
                    };
                    let c = pos + rel;
                    if c >= e0 {
                        break; // candidate starts in the next chunk's region
                    }
                    let ms = match re.find_at(data, c) {
                        Some(m) => m.start(),
                        None => break,
                    };
                    if ms >= e0 {
                        break; // match starts in the next chunk; that worker reports it
                    }
                    out.push(ms);
                    pos = c + 1;
                }
                out
            }));
        }
        for h in handles {
            parts.push(h.join().unwrap_or_default());
        }
    });
    let mut all: Vec<usize> = parts.into_iter().flatten().collect();
    all.sort_unstable();
    let mut cur = 0usize;
    let mut nlpos = 0usize;
    let mut ln = 1usize;
    for ms in all {
        if ms < cur {
            continue;
        }
        ln += memchr::memchr_iter(b'\n', &data[nlpos..ms]).count();
        let ls = memchr::memrchr(b'\n', &data[..ms])
            .map(|x| x + 1)
            .unwrap_or(0);
        let le = memchr::memchr(b'\n', &data[ms..])
            .map(|x| ms + x)
            .unwrap_or(n);
        add_row(st, path, data, ls, le, ln, binary);
        if le >= n {
            break;
        }
        cur = le + 1;
        nlpos = le + 1;
        ln += 1;
    }
    true
}

fn grep_one_file(
    p: &Path,
    re: Option<&regex::bytes::Regex>,
    pf: Option<&Prefilter>,
    needle: &Option<Vec<u8>>,
    ic: bool,
    scratch: &mut [u8],
    st: &mut GrepState<'_>,
) {
    if crate::mcp::cancel_requested() {
        st.stop = true;
        return;
    }
    let path_s = p.to_string_lossy().into_owned();
    let mut f = match File::open(p) {
        Ok(f) => f,
        Err(_) => return,
    };
    let size = match f.metadata() {
        Ok(m) => m.len(),
        Err(_) => return,
    };
    if let Some(mb) = st.maxb {
        if size > mb {
            st.skip_large += 1;
            return;
        }
    }
    let mut hn = 0usize;
    while hn < scratch.len() {
        match f.read(&mut scratch[hn..]) {
            Ok(0) => break,
            Ok(k) => hn += k,
            Err(_) => break,
        }
    }
    if scratch[..hn].contains(&0) && !st.binary {
        st.skip_bin += 1;
        return;
    }

    if size > BIG {
        // stream line by line (text) or chunked raw bytes (binary)
        if f.seek(SeekFrom::Start(0)).is_err() {
            return;
        }
        if st.binary {
            if let Some(nd) = needle {
                // literal binary: chunked memmem, "line" = byte offset
                let ch = 4 * 1024 * 1024usize;
                let mut carry: Vec<u8> = Vec::new();
                let mut base = 0usize;
                let keep = std::cmp::max(2048, 2 * nd.len() + 16);
                let mut last_end: i64 = -1;
                loop {
                    if crate::mcp::cancel_requested() {
                        st.stop = true;
                        break;
                    }
                    let mut chunk = vec![0u8; ch];
                    let mut k = 0usize;
                    while k < ch {
                        match f.read(&mut chunk[k..]) {
                            Ok(0) => break,
                            Ok(n) => k += n,
                            Err(_) => break,
                        }
                    }
                    if k == 0 && carry.is_empty() {
                        break;
                    }
                    let mut data = Vec::with_capacity(carry.len() + k);
                    data.extend_from_slice(&carry);
                    data.extend_from_slice(&chunk[..k]);
                    let hay: Option<Vec<u8>> = if ic {
                        Some(data.to_ascii_lowercase())
                    } else {
                        None
                    };
                    let hay_slice: &[u8] = hay.as_deref().unwrap_or(&data);
                    let mut pos = 0usize;
                    let mut hit_files_only = false;
                    while pos <= data.len() && !st.stop {
                        let rel = match memchr::memmem::find(&hay_slice[pos..], nd) {
                            Some(r) => r,
                            None => break,
                        };
                        let m = pos + rel;
                        let off = base + m;
                        if (off as i64) >= last_end {
                            record_row(st, &path_s, off, bin_snippet(&data, m));
                            last_end = (base + m + nd.len()) as i64;
                            if st.files_only || st.stop {
                                hit_files_only = st.files_only;
                                break;
                            }
                            pos = m + std::cmp::max(1, nd.len());
                        } else {
                            pos = m + 1;
                        }
                    }
                    if st.stop || hit_files_only || k == 0 {
                        break;
                    }
                    if data.len() > keep {
                        carry = data[data.len() - keep..].to_vec();
                        base += data.len() - keep;
                    } else {
                        carry = data;
                    }
                }
            } else {
                // big binary + regex: a full-file scan is the only way to guarantee
                // matches spanning arbitrary chunk edges. It needs a finite size cap:
                // reject unlimited mode explicitly rather than loading any-size files.
                let Some(cap) = st.maxb else {
                    st.fatal = Some(
                        "ff grep: max_file_size_mb=0 (unlimited) is not supported for >32 MB binary files with regex patterns; use a literal pattern or set a finite max_file_size_mb".to_string(),
                    );
                    st.stop = true;
                    return;
                };
                // Re-check real bytes while reading (metadata() may be stale if the
                // file is still growing); never read more than cap+1 bytes.
                let mut data: Vec<u8> = Vec::with_capacity((size.min(cap)).min(64 << 20) as usize);
                if (&mut f)
                    .take(cap.saturating_add(1))
                    .read_to_end(&mut data)
                    .is_err()
                {
                    return;
                }
                if data.len() as u64 > cap {
                    st.skip_large += 1;
                    return;
                }
                grep_scan_regex(
                    &data,
                    re.expect("regex compiled for non-literal patterns"),
                    pf,
                    true,
                    &path_s,
                    st,
                );
            }
        } else {
            // big text: stream lines (each line capped so a giant line cannot
            // allocate an unbounded buffer; the remainder is drained)
            let mut br = BufReader::with_capacity(1 << 20, f);
            let mut raw: Vec<u8> = Vec::new();
            let mut lineno = 0usize;
            loop {
                if crate::mcp::cancel_requested() {
                    st.stop = true;
                    break;
                }
                let (n, trunc) = match read_line_bounded(&mut br, &mut raw, LINE_LIMIT) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                if n == 0 {
                    break;
                }
                if trunc {
                    st.long_lines += 1;
                }
                lineno += 1;
                let hit = if let Some(nd) = needle {
                    if ic {
                        raw.to_ascii_lowercase()
                            .windows(nd.len())
                            .any(|w| w == nd.as_slice())
                    } else {
                        memchr::memmem::find(&raw, nd).is_some()
                    }
                } else {
                    re.expect("regex compiled for non-literal patterns")
                        .is_match(&raw)
                };
                if hit {
                    let mut end = raw.len();
                    while end > 0 && (raw[end - 1] == b'\n' || raw[end - 1] == b'\r') {
                        end -= 1;
                    }
                    let mut t = text_of(&raw[..end], false);
                    if trunc && !t.ends_with("...[truncated]") {
                        t.push_str("...[truncated]");
                    }
                    record_row(st, &path_s, lineno, t);
                    if st.files_only || st.stop {
                        break;
                    }
                }
            }
        }
        return;
    }

    // Small/medium file: use the 8 KiB head when it holds the whole file, else
    // read the rest into memory. (No mmap: if a log file is rotated/truncated by
    // another process while mapped, touching the stale pages can raise
    // EXCEPTION_IN_PAGE_ERROR and take down the whole MCP server.)
    // The head usually holds the whole file for small files: scan it in place
    // instead of copying into a fresh Vec and issuing another read.
    if hn as u64 >= size {
        let data = &scratch[..hn];
        if let Some(nd) = needle {
            grep_scan_literal(data, nd, ic, st.binary, &path_s, st);
        } else {
            grep_scan_regex(
                data,
                re.expect("regex compiled for non-literal patterns"),
                pf,
                st.binary,
                &path_s,
                st,
            );
        }
        return;
    }
    let mut data = Vec::with_capacity(size as usize + 1);
    data.extend_from_slice(&scratch[..hn]);
    if f.read_to_end(&mut data).is_err() {
        return;
    }
    if let Some(nd) = needle {
        grep_scan_literal(&data, nd, ic, st.binary, &path_s, st);
    } else {
        grep_scan_regex(
            &data,
            re.expect("regex compiled for non-literal patterns"),
            pf,
            st.binary,
            &path_s,
            st,
        );
    }
}

pub fn cmd_grep(a: &Args, cx: &mut Ctx) -> CmdResult {
    let pattern = a.str("pattern");
    if pattern.is_empty() {
        return Err(
            "ff grep: empty pattern is not supported (use .* to match every line)".to_string(),
        );
    }
    let paths = a.list("paths");
    if paths.is_empty() {
        // argparse would have caught this; keep a defensive message
        return Err("the following arguments are required: paths".to_string());
    }
    let ignore_case = a.flag("ignore_case");
    let max = a.int_or("max", 0).max(0) as usize;
    let files_only = a.flag("files_only");
    let binary = a.flag("binary");
    const MAX_FILE_SIZE_MB_CAP: f64 = 256.0;
    let max_file_size = a.float_or("max_file_size", 64.0);
    if !max_file_size.is_finite() || max_file_size < 0.0 || max_file_size > MAX_FILE_SIZE_MB_CAP {
        return Err(format!(
            "ff grep: --max-file-size must be 0 (unlimited) or a finite value in (0, {}] MiB (got {})",
            MAX_FILE_SIZE_MB_CAP, max_file_size
        ));
    }

    let maxb: Option<u64> = if max_file_size > 0.0 {
        Some((max_file_size * 1024.0 * 1024.0) as u64)
    } else {
        None
    };

    let literal = is_literal_pattern(&pattern);
    let ascii_pat = pattern.is_ascii();
    // literal fast path when pattern is literal and (not ignore-case or ASCII)
    let use_literal = literal && (!ignore_case || ascii_pat);
    let needle: Option<Vec<u8>> = if use_literal {
        Some(if ignore_case {
            pattern.to_ascii_lowercase().into_bytes()
        } else {
            pattern.clone().into_bytes()
        })
    } else {
        None
    };
    // Only build the regex when the literal fast path is not taken: compiling a
    // regex (plus any prefilter) is a measurable share of a small grep call.
    let re: Option<regex::bytes::Regex> = if use_literal {
        None
    } else {
        Some(
            match regex::bytes::RegexBuilder::new(&pattern)
                .case_insensitive(ignore_case)
                .multi_line(true)
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    return Err(format!("ff grep: bad pattern: {}", e));
                }
            },
        )
    };
    // Fast prefilter for regexes with a required ASCII literal prefix
    // (e.g. -i 'needle_[a-z]+' -> LeftmostFirst Aho-Corasick over the case variants).
    let pref: Option<Prefilter> = if use_literal {
        None
    } else {
        build_regex_prefilter(&pattern, ignore_case)
    };

    let out = &mut *cx.out;
    let err = &mut *cx.err;
    let mut st = GrepState {
        out,
        seen: HashSet::new(),
        count: 0,
        files_only,
        max,
        binary,
        maxb,
        skip_bin: 0,
        skip_large: 0,
        long_lines: 0,
        stop: false,
        fatal: None,
    };

    // Reused 8 KiB head buffer: avoid a fresh allocation + zeroing per file.
    let mut scratch = vec![0u8; 8192];

    'outer: for root in &paths {
        reject_device_path("grep", root)?;
        if crate::mcp::cancel_requested() {
            st.stop = true;
            break 'outer;
        }
        let is_file = fs::metadata(root).map(|m| m.is_file()).unwrap_or(false);
        if is_file {
            grep_one_file(
                Path::new(root),
                re.as_ref(),
                pref.as_ref(),
                &needle,
                ignore_case,
                &mut scratch,
                &mut st,
            );
            if st.stop {
                break 'outer;
            }
        } else {
            // Python's walk() starts from os.path.abspath(root): dir roots print absolute paths
            let abs_root = py_abspath(root);
            let stop = walk_files_visit(&abs_root, |fp| {
                if st.stop || crate::mcp::cancel_requested() {
                    st.stop = true;
                    return false;
                }
                grep_one_file(
                    fp,
                    re.as_ref(),
                    pref.as_ref(),
                    &needle,
                    ignore_case,
                    &mut scratch,
                    &mut st,
                );
                !st.stop
            });
            if !stop || st.stop {
                break 'outer;
            }
        }
    }

    if let Some(msg) = st.fatal.take() {
        return Err(msg);
    }

    if st.skip_bin > 0 || st.skip_large > 0 || st.long_lines > 0 {
        let _ = writeln!(
            err,
            "[grep: skipped {} binary, {} oversized (>max_file_size) file(s); {} over-long line(s) capped at {} bytes]",
            st.skip_bin, st.skip_large, st.long_lines, LINE_LIMIT
        );
    }
    if st.count == 0 {
        Ok(3)
    } else {
        Ok(0)
    }
}
