// grep.rs — cmd_grep: literal (memmem / Aho-Corasick ci) + regex (bytes regex), bounded reads (no mmap).
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::fsops::{par_threads, py_abspath, reject_device_path, walk_files_visit};
use crate::util::{read_line_bounded, Args, CmdResult, Ctx};

const BIG: u64 = 32 * 1024 * 1024;
const LINE_LIMIT: usize = 4 * 1024 * 1024;
/// Directory grep: files buffered per parallel batch, and the batch size below
/// which the sequential path is cheaper than waking a pool.
const GREP_BATCH: usize = 1024;
const GREP_PAR_MIN: usize = 64;
/// ASCII case-insensitive literals (Aho-Corasick) are scanned in chunk-parallel
/// from this size on. Case-sensitive literals and regexes stay sequential: on the
/// Windows benchmark the thread start-up cost exceeded their scan-time saving.
const PAR_AC_MIN: usize = 8 * 1024 * 1024;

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

/// Literal matcher.  Case-sensitive uses a prebuilt memmem Finder; ASCII
/// case-insensitive uses Aho-Corasick with `ascii_case_insensitive` so the
/// haystack never needs a whole-buffer lowercase copy.
enum NeedleKind {
    // Boxed: a memmem Finder is ~288 bytes, AhoCorasick ~24 (large_enum_variant).
    Exact(Box<memchr::memmem::Finder<'static>>),
    AsciiCI(aho_corasick::AhoCorasick),
}

struct Needle {
    len: usize,
    kind: NeedleKind,
}

impl Needle {
    fn new(pat: &str, ic: bool) -> Needle {
        let len = pat.len();
        let kind = if ic {
            let lower = pat.to_ascii_lowercase().into_bytes();
            let ac = aho_corasick::AhoCorasickBuilder::new()
                .ascii_case_insensitive(true)
                .match_kind(aho_corasick::MatchKind::LeftmostFirst)
                .build(&[lower])
                .expect("single non-empty pattern always builds");
            NeedleKind::AsciiCI(ac)
        } else {
            NeedleKind::Exact(Box::new(
                memchr::memmem::Finder::new(pat.as_bytes()).into_owned(),
            ))
        };
        Needle { len, kind }
    }
    fn find(&self, hay: &[u8]) -> Option<usize> {
        match &self.kind {
            NeedleKind::Exact(f) => f.find(hay),
            NeedleKind::AsciiCI(ac) => ac.find(hay).map(|m| m.start()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn grep_scan_literal(data: &[u8], nd: &Needle, binary: bool, path: &str, st: &mut GrepState<'_>) {
    let n = data.len();
    if binary {
        // binary mode: report byte offset + printable snippet for every match
        let mut pos = 0usize;
        while pos <= n && !st.stop {
            let rel = match nd.find(&data[pos..]) {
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
            pos = m + std::cmp::max(1, nd.len);
        }
        return;
    }
    let mut pos = 0usize;
    let mut nlpos = 0usize;
    let mut ln = 1usize;
    while pos <= n && !st.stop {
        let rel = match nd.find(&data[pos..]) {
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

/// Render already-sorted match start offsets into rows: one row per line that
/// contains a match (same line-number / line-extraction rules as the scans).
fn emit_sorted_matches(data: &[u8], positions: &[usize], path: &str, st: &mut GrepState<'_>) {
    let n = data.len();
    let mut cur = 0usize;
    let mut nlpos = 0usize;
    let mut ln = 1usize;
    for &ms in positions {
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
        add_row(st, path, data, ls, le, ln, false);
        if st.files_only || st.stop || le >= n {
            break;
        }
        cur = le + 1;
        nlpos = le + 1;
        ln += 1;
    }
}

/// Per-chunk match cap for the chunk-parallel scan: a dense file (e.g. `grep -i a`
/// over minified text) would otherwise collect one `usize` per matching byte;
/// beyond this the caller falls back to the serial scan, which streams rows.
const PAR_CHUNK_MATCH_CAP: usize = 16 * 1024;

/// Chunk-parallel scan for ASCII case-insensitive literal needles: each thread
/// finds matches starting inside its slice (reading up to len-1 bytes past the
/// end so boundary-straddling matches are seen whole), then the main thread
/// merges in order (first match per line).  Declines when flags forbid
/// reordering/timeouts, the input is small, or a chunk is too dense.
fn grep_scan_literal_parallel(
    data: &[u8],
    nd: &Needle,
    path: &str,
    st: &mut GrepState<'_>,
) -> bool {
    let n = data.len();
    if st.binary || st.files_only || st.max > 0 || n < PAR_AC_MIN {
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
    let overlap = nd.len.saturating_sub(1);
    let cancel = crate::mcp::current_cancel();
    let mut parts: Vec<(Vec<usize>, bool)> = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for i in 0..nthr {
            let s0 = i * chunk;
            if s0 >= n {
                break;
            }
            let e0 = (s0 + chunk).min(n);
            let scan_end = (e0 + overlap).min(n);
            let cancel = cancel.clone();
            handles.push(scope.spawn(move || {
                crate::mcp::set_current_cancel(cancel);
                let mut out: Vec<usize> = Vec::new();
                let mut capped = false;
                let mut pos = s0;
                while pos < e0 {
                    if crate::mcp::cancel_requested() {
                        break;
                    }
                    let rel = match nd.find(&data[pos..scan_end]) {
                        Some(r) => r,
                        None => break,
                    };
                    let m = pos + rel;
                    if m >= e0 {
                        break; // match starts in the next chunk's region
                    }
                    if out.len() >= PAR_CHUNK_MATCH_CAP {
                        capped = true;
                        break;
                    }
                    out.push(m);
                    pos = m + 1;
                }
                (out, capped)
            }));
        }
        for h in handles {
            parts.push(h.join().unwrap_or((Vec::new(), true)));
        }
    });
    if crate::mcp::cancel_requested() {
        st.stop = true; // cancelled: drop partial results, caller sees stop
        return true;
    }
    if parts.iter().any(|(_, capped)| *capped) {
        return false; // dense file: serial scan streams rows instead
    }
    let mut all: Vec<usize> = parts.into_iter().flat_map(|(v, _)| v).collect();
    all.sort_unstable();
    emit_sorted_matches(data, &all, path, st);
    true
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

/// Compiled regex + optional prefilter cache (MCP server is long-lived and the
/// same patterns are searched repeatedly).  Bounded to 32 entries, FIFO.
type CompiledRegex = (Arc<regex::bytes::Regex>, Option<Arc<Prefilter>>);

fn compile_regex_cached(pattern: &str, ic: bool) -> Result<CompiledRegex, String> {
    static CACHE: OnceLock<Mutex<Vec<(String, CompiledRegex)>>> = OnceLock::new();
    // Only short patterns are cached: a huge pattern can compile to a large
    // automaton/prefilter that would otherwise stay resident for the process
    // lifetime (MCP server).
    let cacheable = pattern.len() <= 4096;
    let key = if cacheable {
        format!("{}:{}", if ic { 'i' } else { 's' }, pattern)
    } else {
        String::new()
    };
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if cacheable {
        if let Ok(g) = cache.lock() {
            if let Some((_, hit)) = g.iter().find(|(k, _)| *k == key) {
                return Ok(hit.clone());
            }
        }
    }
    let re = regex::bytes::RegexBuilder::new(pattern)
        .case_insensitive(ic)
        .multi_line(true)
        .build()
        .map_err(|e| format!("ff grep: bad pattern: {}", e))?;
    let re = Arc::new(re);
    let pf = build_regex_prefilter(pattern, ic).map(Arc::new);
    if cacheable {
        if let Ok(mut g) = cache.lock() {
            if g.len() >= 32 {
                g.remove(0);
            }
            g.push((key, (re.clone(), pf.clone())));
        }
    }
    Ok((re, pf))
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

/// Per-invocation search inputs shared by every file (cheap to copy).
#[derive(Clone, Copy)]
struct GrepCtx<'a> {
    re: Option<&'a regex::bytes::Regex>,
    pf: Option<&'a Prefilter>,
    needle: Option<&'a Needle>,
}

fn grep_scan_buffer(data: &[u8], g: &GrepCtx<'_>, path: &str, st: &mut GrepState<'_>) {
    if let Some(nd) = g.needle {
        if matches!(&nd.kind, NeedleKind::AsciiCI(_))
            && grep_scan_literal_parallel(data, nd, path, st)
        {
            return;
        }
        grep_scan_literal(data, nd, st.binary, path, st);
    } else if let Some(re) = g.re {
        grep_scan_regex(data, re, g.pf, st.binary, path, st);
    }
}

fn grep_one_file(p: &Path, g: &GrepCtx<'_>, scratch: &mut [u8], st: &mut GrepState<'_>) {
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
        grep_stream_file(f, size, &path_s, g, st);
        return;
    }

    // Small/medium file: use the 8 KiB head when it holds the whole file, else
    // read the rest into memory. (No mmap: if a log file is rotated/truncated by
    // another process while mapped, touching the stale pages can raise
    // EXCEPTION_IN_PAGE_ERROR and take down the whole MCP server.)
    // The head usually holds the whole file for small files: scan it in place
    // instead of copying into a fresh Vec and issuing another read.
    if hn as u64 >= size {
        grep_scan_buffer(&scratch[..hn], g, &path_s, st);
        return;
    }
    let mut data: Vec<u8> = Vec::with_capacity(size as usize + 1);
    data.extend_from_slice(&scratch[..hn]);
    // Bounded read: never load more than BIG+1 bytes even if the file grew
    // after metadata(); if it did exceed the threshold, stream it instead.
    let remain = BIG.saturating_add(1).saturating_sub(data.len() as u64);
    if (&f).take(remain).read_to_end(&mut data).is_err() {
        return;
    }
    if data.len() as u64 > BIG {
        drop(data);
        if f.seek(SeekFrom::Start(0)).is_err() {
            return;
        }
        grep_stream_file(f, size, &path_s, g, st);
        return;
    }
    grep_scan_buffer(&data, g, &path_s, st);
}

/// Files larger than BIG: stream line by line (text) or in raw chunks (binary).
fn grep_stream_file(mut f: File, size: u64, path_s: &str, g: &GrepCtx<'_>, st: &mut GrepState<'_>) {
    if f.seek(SeekFrom::Start(0)).is_err() {
        return;
    }
    if st.binary {
        if let Some(nd) = g.needle {
            // literal binary: chunked memmem, "line" = byte offset
            let ch = 4 * 1024 * 1024usize;
            let mut carry: Vec<u8> = Vec::new();
            let mut base = 0usize;
            let keep = std::cmp::max(2048, 2 * nd.len + 16);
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
                let mut pos = 0usize;
                let mut hit_files_only = false;
                while pos <= data.len() && !st.stop {
                    let rel = match nd.find(&data[pos..]) {
                        Some(r) => r,
                        None => break,
                    };
                    let m = pos + rel;
                    let off = base + m;
                    if (off as i64) >= last_end {
                        record_row(st, path_s, off, bin_snippet(&data, m));
                        last_end = (base + m + nd.len) as i64;
                        if st.files_only || st.stop {
                            hit_files_only = st.files_only;
                            break;
                        }
                        pos = m + std::cmp::max(1, nd.len);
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
            let mut data: Vec<u8> = Vec::with_capacity(size.min(cap).min(64 << 20) as usize);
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
            let Some(re) = g.re else {
                return;
            };
            grep_scan_regex(&data, re, g.pf, true, path_s, st);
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
            let hit = if let Some(nd) = g.needle {
                nd.find(&raw).is_some()
            } else {
                match g.re {
                    Some(re) => re.is_match(&raw),
                    None => false,
                }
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
                record_row(st, path_s, lineno, t);
                if st.files_only || st.stop {
                    break;
                }
            }
        }
    }
}

/// Everything one file produced, for merging parallel results in order.
struct FileOut {
    buf: Vec<u8>,
    count: u64,
    skip_bin: u64,
    skip_large: u64,
    long_lines: u64,
    stop: bool,
    overflow: bool,
    fatal: Option<String>,
}

/// Per-file buffer cap for parallel grep: a file whose rows exceed this is
/// re-run serially so memory stays bounded no matter how long its output is.
const FILE_OUT_CAP: usize = 8 * 1024 * 1024;
/// Batch-wide cap on buffered rows across all workers (each worker reserves from
/// this budget before buffering; exhausted budget makes later files fall back to
/// the serial streaming path, so one batch holds at most ~16 MiB of output).
const BATCH_OUT_BUDGET: usize = 16 * 1024 * 1024;

struct CapBuf {
    buf: Vec<u8>,
    cap: usize,
    overflow: bool,
    budget: Arc<AtomicUsize>,
}

impl Write for CapBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if !self.overflow {
            let fits = self.buf.len() + b.len() <= self.cap && {
                let mut cur = self.budget.load(Ordering::Relaxed);
                loop {
                    if b.len() > cur {
                        break false;
                    }
                    match self.budget.compare_exchange_weak(
                        cur,
                        cur - b.len(),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break true,
                        Err(c) => cur = c,
                    }
                }
            };
            if fits {
                self.buf.extend_from_slice(b);
            } else {
                self.overflow = true;
                self.buf = Vec::new();
            }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn grep_one_collect(
    p: &Path,
    g: &GrepCtx<'_>,
    scratch: &mut [u8],
    binary: bool,
    maxb: Option<u64>,
    budget: Arc<AtomicUsize>,
) -> FileOut {
    let mut capbuf = CapBuf {
        buf: Vec::new(),
        cap: FILE_OUT_CAP,
        overflow: false,
        budget,
    };
    let mut st = GrepState {
        out: &mut capbuf,
        seen: HashSet::new(),
        count: 0,
        files_only: false,
        max: 0,
        binary,
        maxb,
        skip_bin: 0,
        skip_large: 0,
        long_lines: 0,
        stop: false,
        fatal: None,
    };
    grep_one_file(p, g, scratch, &mut st);
    let count = st.count;
    let skip_bin = st.skip_bin;
    let skip_large = st.skip_large;
    let long_lines = st.long_lines;
    let stop = st.stop;
    let fatal = st.fatal.take();
    drop(st);
    let overflow = capbuf.overflow;
    FileOut {
        buf: if overflow { Vec::new() } else { capbuf.buf },
        count,
        skip_bin,
        skip_large,
        long_lines,
        stop,
        overflow,
        fatal,
    }
}

fn grep_batch_parallel(
    batch: &[PathBuf],
    g: &GrepCtx<'_>,
    threads: usize,
    binary: bool,
    maxb: Option<u64>,
) -> Vec<Option<FileOut>> {
    let n = batch.len();
    let workers = threads.min(n);
    let next = AtomicUsize::new(0);
    let budget = Arc::new(AtomicUsize::new(BATCH_OUT_BUDGET));
    let (tx, rx) = std::sync::mpsc::channel::<(usize, FileOut)>();
    let cancel = crate::mcp::current_cancel();
    {
        let next = &next;
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let tx = tx.clone();
                let cancel = cancel.clone();
                let budget = budget.clone();
                scope.spawn(move || {
                    crate::mcp::set_current_cancel(cancel);
                    let mut scratch = vec![0u8; 8192];
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            break;
                        }
                        if crate::mcp::cancel_requested() {
                            break;
                        }
                        let out = grep_one_collect(
                            &batch[i],
                            g,
                            &mut scratch,
                            binary,
                            maxb,
                            budget.clone(),
                        );
                        let stop = out.stop;
                        if tx.send((i, out)).is_err() {
                            break;
                        }
                        if stop {
                            break;
                        }
                    }
                });
            }
        });
    }
    let mut out: Vec<Option<FileOut>> = (0..n).map(|_| None).collect();
    for (i, o) in rx.try_iter() {
        out[i] = Some(o);
    }
    out
}

/// Run one buffered batch: sequentially for tiny batches, else on a pool, and
/// merge in original file order so output and counters match a serial walk.
fn grep_batch(
    batch: &mut Vec<PathBuf>,
    g: &GrepCtx<'_>,
    threads: usize,
    scratch: &mut [u8],
    st: &mut GrepState<'_>,
) {
    if batch.is_empty() {
        return;
    }
    if threads <= 1 || batch.len() < GREP_PAR_MIN {
        for p in batch.drain(..) {
            if st.stop {
                break;
            }
            grep_one_file(&p, g, scratch, st);
        }
        batch.clear();
        return;
    }
    let results = grep_batch_parallel(batch, g, threads, st.binary, st.maxb);
    for (i, o) in results.into_iter().enumerate() {
        if st.stop || st.fatal.is_some() {
            break;
        }
        let Some(o) = o else { continue };
        if o.overflow {
            // Rare: this file alone would buffer more than FILE_OUT_CAP; re-run
            // it on the main thread, streaming straight to the real output.
            if i < batch.len() {
                grep_one_file(&batch[i], g, scratch, st);
            }
            continue;
        }
        st.count += o.count;
        st.skip_bin += o.skip_bin;
        st.skip_large += o.skip_large;
        st.long_lines += o.long_lines;
        if st.fatal.is_none() {
            st.fatal = o.fatal;
        }
        let _ = st.out.write_all(&o.buf);
        if o.stop || st.fatal.is_some() {
            st.stop = true;
            break;
        }
    }
    batch.clear();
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
    let needle: Option<Needle> = if use_literal {
        Some(Needle::new(&pattern, ignore_case))
    } else {
        None
    };
    // Only build the regex when the literal fast path is not taken: compiling a
    // regex (plus any prefilter) is a measurable share of a small grep call, so
    // compiled patterns are cached for the lifetime of the process.
    let (re, pref): (Option<Arc<regex::bytes::Regex>>, Option<Arc<Prefilter>>) = if use_literal {
        (None, None)
    } else {
        match compile_regex_cached(&pattern, ignore_case) {
            Ok((r, p)) => (Some(r), p),
            Err(e) => return Err(e),
        }
    };
    let g = GrepCtx {
        re: re.as_deref(),
        pf: pref.as_deref(),
        needle: needle.as_ref(),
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
    let threads = par_threads();
    // Parallel file pool only where per-file output is pure rows: `max` and
    // `files_only` need the serial early-stop / dedup arbitration.
    let parallel_ok = !files_only && max == 0 && threads > 1;

    'outer: for root in &paths {
        reject_device_path("grep", root)?;
        if crate::mcp::cancel_requested() {
            st.stop = true;
            break 'outer;
        }
        let is_file = fs::metadata(root).map(|m| m.is_file()).unwrap_or(false);
        if is_file {
            grep_one_file(Path::new(root), &g, &mut scratch, &mut st);
            if st.stop || st.fatal.is_some() {
                break 'outer;
            }
        } else if parallel_ok {
            // Python's walk() starts from os.path.abspath(root): dir roots print absolute paths
            let abs_root = py_abspath(root);
            let mut batch: Vec<PathBuf> = Vec::with_capacity(GREP_BATCH);
            let walked = walk_files_visit(&abs_root, |fp| {
                if st.stop || crate::mcp::cancel_requested() {
                    st.stop = true;
                    return false;
                }
                batch.push(fp.to_path_buf());
                if batch.len() >= GREP_BATCH {
                    grep_batch(&mut batch, &g, threads, &mut scratch, &mut st);
                }
                !st.stop
            });
            if !st.stop {
                grep_batch(&mut batch, &g, threads, &mut scratch, &mut st);
            }
            if !walked || st.stop {
                break 'outer;
            }
        } else {
            let abs_root = py_abspath(root);
            let stop = walk_files_visit(&abs_root, |fp| {
                if st.stop || crate::mcp::cancel_requested() {
                    st.stop = true;
                    return false;
                }
                grep_one_file(fp, &g, &mut scratch, &mut st);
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
