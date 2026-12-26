# Changelog

## Unreleased — security & correctness hardening (second external review)

- **Bundled SQLite upgraded**: `rusqlite` 0.32 → 0.41 (`libsqlite3-sys` 0.30.1 → 0.39.1, SQLite 3.54.1; fixes CVE-2026-119375 / RUSTSEC-2026-0459). MSRV is now Rust 1.89.
- **No CWD executable hijack**: system tools are started by absolute path (`%SystemRoot%\explorer.exe`, `%SystemRoot%\System32\{cmd,taskkill,curl,schtasks,powershell}.exe`); `pwsh`/`sh`/`bash` are resolved through PATH manually instead of CreateProcess's CWD-first search; `restart`'s detached `__relaunch` helper uses the absolute explorer path.
- **`grep`**: the parallel prefix-prefilter scan now overlaps chunk windows by the longest required prefix, so matches straddling a chunk boundary on large files are no longer missed; an empty pattern is rejected with a normal error (previously panicked via `windows(0)` on >32 MB text with `ignore_case`, or looped in the binary path); zero-length needles cannot stall scans.
- **`run`**: timeout is enforced with a Windows Job Object (whole process tree, including grandchildren that inherit stdout/stderr after the direct child exits) and also bounds the pipe-reader wait; fallback `taskkill` uses its absolute path. `--elevate` now actually redirects stdin, honours `max_bytes`, captures `ps`/`pwsh` output (missing newline fix), and kills the elevated tree / waits before cleanup on timeout.
- **`query` / `--db` readers**: connections are opened with `SQLITE_OPEN_READ_ONLY`, and `query` rejects statements SQLite does not classify as read-only (`ATTACH`, `VACUUM INTO`, DML, ...).
- **`clip`**: the clipboard text scan is bounded by `GlobalSize` (no out-of-bounds read on a non-NUL-terminated CF_UNICODETEXT).
- **`restart`**: creation time is captured in the snapshot, verified when opening, and target handles are held until `TerminateProcess` (PID-reuse safe, same approach as `job`).
- **`rm --trash`**: now requires `-r` for directories just like permanent delete (matches the tool description).
- **MCP/docs**: `grep.pattern` schema has `minLength: 1`; `restart` description no longer claims WMI (it is the detached helper since 3.2.0); README test count updated.
- **Tests**: `tests/test_ffr.py` is now 50 checks and adds regressions for parallel grep boundaries, empty-pattern rejection (CLI + MCP), read-only query, CWD-hijack (cmd/powershell), inherited-pipe timeout, held-handle restart and `rm --trash`.
- **CI / style**: actions pinned to commit SHAs, `permissions: contents: read`, `cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings` gates, `cargo audit` step; tree is `cargo fmt` + clippy clean (dead-code/FFI naming lints allowed crate-wide where they reflect Win32 declarations).

## 3.3.0 — 2026-12-26

Security & robustness hardening (from an external review):

- **MCP stdin conflict**: over MCP, `write stdin=true` and `run stdin="-"` are now rejected with an ordinary error (host stdin is the JSON-RPC channel — previously this deadlocked the whole server). CLI stdin still works.
- **Numeric bounds**: `watch --seconds` and `--budget` (`du`/`big`/`recent`/`find`/`report`) are validated as finite 0..86400; `restart --wait` 0..3600. Values like `1e308` previously aborted the process (`panic=abort`) and now return a normal error.
- **`write --old/--new` patch is byte-exact** (binary safe; no more UTF-8 lossy rewrite of the whole file).
- **`mv`** refuses to overwrite an existing destination unless `--force`; the copy+delete fallback now happens only on a real cross-device error.
- **`cp -r`** refuses to copy a directory into itself.
- **`job`**: stores and verifies the process creation time (PID-reuse-safe alive/stop); `job logs` streams, `--tail` reads backwards in chunks instead of loading the whole log.
- **MCP protocol/schema**: `initialize` negotiates one of the supported protocol versions (`2026-07-28`, `2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`; fallback `2025-03-26`) instead of echoing arbitrary strings; `index.exclude` accepts a single string glob; `batch` description matches its `{results: [...]}` shape; schemas allow `exclude` string|array and `mv.force`.
- **`fetch`**: `http://`/`https://` URLs only, `--` terminator, `--proto`/`--proto-redir =http,https`, max 10 redirects.
- **`run` timeout** kills the whole process tree on Windows (`taskkill /T /F`, exit 124).
- Added `tests/test_ffr.py` (38 checks: MCP protocol/schema, filesystem safety, FFI smoke).

## 3.2.1 — 2026-12-26

- `restart`: relaunching MSIX/Store packaged apps goes through `explorer.exe shell:AppsFolder\<AUMID>` (AUMID from `GetApplicationUserModelId`); a direct `CreateProcess` of a packaged exe starts it window-less.

## 3.2.0 — 2026-12-26

- New `restart` CLI command / MCP tool: kill processes by image name or pid (critical-process guards), then delay-relaunch the main instance via a detached helper that survives the parent's kill-on-close job. 36 tools total.

## 3.1.0 — 2026-12-25

- Host-side action tools (21 new MCP tools, 35 total): `run write cp mv rm mkdir touch reg eventlog svc net sysinfo handles windows clip screen schedule open fetch job batch`.

## 3.0.0 — 2026-12-25

- Rust port of ff (Python 2.2): 14 read-only file/search tools (`ls stat du report big recent find grep read index diff query watch usn`), MCP stdio server, CLI.
