# Changelog

## Unreleased — hardening follow-up (seventh external review)

Triage of the external audit table against `00e3ac7`: all real non-design findings are fixed; design-intent items I-1 (MCP tool annotations / category toggle) and I-2 (CC Switch required by default) remain intentionally unchanged. Authenticode signing remains impossible without a certificate: L-16 adds `--locked` builds plus SHA-256 checksum generation in CI and documentation, and releases are marked unsigned.

- **State file safety (H-1)**: `du`/`big`/`recent`/`find`/`report` state files carry a magic header (`ff-state-v1`), are written atomically (temp + replace), and explicit `--state` paths pointing at a directory or an existing non-state file are refused (`load_state` requires the magic; `drop_state` never deletes non-state files). `find --limit` is bounded to 0..100000.
- **Cancellation and value bounds (M-1, M-10)**: `query` takes `--timeout` (default 30 s, 1..86400) and observes cancellation through SQLite's progress handler; cell values cap at 1 MiB, total output around 64 MiB, `limit` at 100000, and truncation is reported (stderr note + JSON `truncated`). Cancellation checks were added to `read`/`ls`/`grep`/`find`/`du`/`big`/`recent`/`report`, `diff`, `db`-backed readers, `job logs`, `eventlog`, `usn`, and the `fetch`/`run` paths.
- **Bounded streaming and reads (M-2, M-3)**: `grep` emits rows while scanning instead of accumulating results (files-only dedupe set capped); long lines in `read` and `grep` are capped at 4 MiB (marker/count); large-file `read --tail` scans backward through a bounded window (falling back to streaming) instead of loading the file; negative selectors are rejected. `grep max_file_size_mb` was already fixed in `603e376` (finite, 0 or ≤256 MiB) and remains covered by tests.
- **Device/pipe paths (M-5)**: `read`, `ls` and `grep` reject `\\.\...`, `//./...`, `GLOBALROOT` pipe/mailslot paths and reserved DOS device names instead of blocking on open.
- **Index safety (M-6)**: `index` validates an existing DB (`entries`/`meta` schema) and refuses to overwrite arbitrary files; snapshots are built in a unique temp DB (a Drop guard cleans temp sidecars on failure/cancel) and replaced atomically.
- **Elevated runs (M-7) + `run` bounds (L-9)**: `--elevate` writes argv/env/cwd/stdio paths to a temp config and launches `ffr __elevrun` via `ShellExecuteExW runas`; the helper builds the child process directly (shell none, cmd, ps, pwsh) without cmd.exe re-parsing metacharacters. `run --max-bytes` is 1..64 MiB (`0` rejected), and the Job Object is created before the suspended child and assigned before resuming it.
- **Recycle Bin safety (M-8)**: `rm --trash` checks every target's volume is fixed (`GetDriveTypeW`) and has an available Recycle Bin (`SHQueryRecycleBinW`), failing with a clear error instead of silently deleting permanently.
- **Process/job safety (M-9, L-1, L-2, L-3)**: `job stop` snapshots and verifies every descendant (PID + creation time) and kills the verified tree; `pid_alive`/`kill_pid` reject missing/unverifiable creation times. `restart` reads image name and creation time from the same handle, expands the critical-process name list, calls `IsProcessCritical` on held handles, and relaunches the verified absolute exe via `lpApplicationName` (`__relaunch <ms> <cwd> <exe> <args> [aumid]`) instead of a bare name resolved from CWD.
- **USN/eventlog bounds (M-11, L-4, L-5)**: `usn` parses `--since` before opening the volume, treats `ERROR_HANDLE_EOF` as normal end, and caps work at 100k records / 500k MFT entries / 30 s (cancellable); `eventlog max` is 1..10000, `EvtNext` timeouts keep polling with cancellation/deadline checks, and remaining handles are closed on cancel.
- **Installer hardening (M-12, L-13, L-14)**: reused/installed binaries are validated with `--version` (exit code + output) and copied with SHA-256 verification; backups get unique suffixes; PATH insertion normalizes case/quotes and bounds length; Claude JSON structure is validated; Python discovery tries `python`, `python3`, `py -3` and checks 3.11+ with `tomllib`/`sqlite3`, propagating helper exit codes. Codex config updates preserve extra top-level ff keys, comments and sub-tables while replacing only `command`/`args`. CC Switch default-required behavior remains by design (I-2).
- **UI/IO fixes (L-6, L-7, L-8, L-10, L-11, L-12)**: clipboard memory is allocated before emptying the clipboard (freed on failure); default `screen` filenames use a unique nanosecond timestamp; `write` patch mode requires `--new` (`--new ""` deletes), rejects empty `--old`, and writes atomically; >32 MiB binary literal grep with `ignore_case` lowercases chunks; `fetch` passes `-q` so `~/.curlrc` is ignored; read-only WAL DBs without `-wal` open `immutable=1` and create no `-wal`/`-shm` sidecars.
- **Build/docs/tests (L-15, L-16, L-17)**: CI clippy/build use `--locked`, CI prints an `ffr.exe.sha256` checksum (binaries remain unsigned — no certificate); `tests/test_ffr.py` requires Python 3.11+ (`tomllib`) with a clear error; dead code removed, glob char classes sanitized, `db_big`/`db_recent`/`db_du` report truncation, and the README version example now matches the actual `ff 3.3-rust` output. Test suite is now **114 checks** (all passing).
- **Design intent, not changed (I-1)**: MCP tool annotations and per-category enable/disable switches remain out of scope.

## Unreleased — hardening follow-up (sixth external review)

- **fetch(out=PATH) cancellation + Job cleanup (P2)**: the `-o FILE` output mode now goes through the same `spawn` + Job Object (`KILL_ON_JOB_CLOSE`) + cancellation watcher path as stdout streaming (no more blocking `status()`), so `notifications/cancelled` and stdin EOF terminate curl in both modes. `assign_child` is checked; if Job assignment fails/unavailable the watcher falls back to `TerminateProcess` on the child PID instead of leaving it untracked.
- **Tests**: `tests/test_ffr.py` is now 84 checks (adds explicit-cancel and stdin-EOF regressions for hanging `fetch(out=PATH, timeout=0)`).

## Unreleased — hardening follow-up (fifth external review)

- **MCP EOF shutdown grace + fetch cancellation (P2)**: `fetch` now puts curl in a Job Object (`KILL_ON_JOB_CLOSE`) and watches the call's cancel token, terminating curl within ~25 ms on cancellation; stdin EOF waits at most 1 s for workers to finish and then exits (Job handles close, child trees die via `KILL_ON_JOB_CLOSE`), so tools that cannot be cancelled no longer block shutdown indefinitely.
- **grep max_file_size_mb validation (P2)**: the value must be finite and either 0 (unlimited) or ≤ 256 MiB; `1e308`, `inf`, NaN and negative values are rejected with a clear error (CLI + MCP), preventing saturation to `u64::MAX` and unbounded whole-file reads.
- **batch escaped tool-name budget (P2)**: tool names are sanitised (control characters → `.`) and clipped by JSON-escaped byte length (≤ 128); tail reserves are computed from each remaining item's actual worst-case serialized size instead of a fixed 512-byte guess, so escape-heavy names cannot push the batch JSON over 2 MiB.
- **Tests**: `tests/test_ffr.py` is now 82 checks (adds hanging-fetch EOF cancellation, grep huge/non-finite max-file-size rejection, escaped tool-name batch budget regression).

## Unreleased — hardening follow-up (fourth external review)

- **install.ps1 TOML safety (P1)**: Codex config updates are delegated to `install_helper.py`: a top-level TOML table scanner skips comments and single/multi-line strings, replaces only the real `[mcp_servers.ff]` table, then reparses with `tomllib` and verifies both `command`/`args` and that the rest of the config is unchanged before an atomic write (plus read-back verification). Multiline strings containing `[mcp_servers.ff]` examples are preserved.
- **MCP EOF cleanup (P2)**: stdin EOF/read errors now set every in-flight cancel token and join all workers before exit; `run` Job objects use `KILL_ON_JOB_CLOSE` (extended limit info, class 9), so remaining child trees die even on abrupt exit; a regression test verifies no orphaned child after EOF.
- **batch JSON validity (P2)**: `batch` budgets the serialized JSON envelope (including `, ` separators), fits each item's text with a char-boundary binary search, adds per-item and top-level `truncated` booleans, and is never post-truncated as a raw string; MCP and `ffr call batch` outputs remain parseable and <= 2 MiB.
- **grep memory bound (P2)**: the big binary regex scan reads through `Read::take(max_file_size + 1)` and re-checks the actual byte count (skips if the file grew past the metadata limit); `max_file_size_mb=0` (unlimited) with binary + regex on >32 MB files is rejected with an explicit error instead of loading unbounded files; scans also honour MCP cancellation per file/chunk.
- **watch handle safety (P2)**: the cancel/timer thread handle is joined before `CloseHandle`, so `CancelIoEx` can no longer run against a closed/reused handle value.
- **CC Switch enforcement (P2)**: missing CC Switch DB, missing Python 3.11+ (`sqlite3` + `tomllib`), or a missing `enabled_codex` column now fail the installer by default; only explicit `-SkipCcSwitch` skips registration.
- **Tests**: `tests/test_ffr.py` is now 78 checks, adding regressions for truncated batch JSON validity (MCP + CLI), grep unlimited binary-regex rejection (CLI + MCP), MCP EOF killing a running child, TOML-safe Codex convergence with multiline-string decoys, and CC Switch failure-by-default/schema checks.

## Unreleased — hardening follow-up (third external review)

- **`grep` (P1)**: large binary files (>32 MiB) with regex patterns are now scanned whole-file (bounded by `max_file_size_mb`, default 64 MiB) instead of a 2048-byte-carry chunked scan that silently dropped long matches straddling a chunk edge (e.g. `A{3000}`). The `memmap2` dependency was removed: files are streamed/read instead of mapped, so a log rotated/truncated by another process cannot raise `EXCEPTION_IN_PAGE_ERROR` and take down the server.
- **MCP hardening (P2)**: request lines are capped at 1 MiB (oversized lines get a JSON-RPC `-32600` error and are drained without killing the server); tool result text is captured through a 2 MiB capped writer (extra bytes counted, explicit truncation marker appended); `batch` allows at most 32 calls and shares the 2 MiB budget; `tools/call` runs on worker threads (max 8 in flight, `-32000` busy error) so `ping`/`tools/list` stay responsive, and `notifications/cancelled` sets a cancel token — `watch` (timer/CancelIoEx) and `run` (kills the job tree, exit 130) abort, and the cancelled call's response is suppressed. `tools/call` inside a JSON-RPC batch array is rejected (`-32600`). `fetch` now streams stdout to the caller's writer and caps collected stderr at 64 KiB instead of buffering the whole response.
- **`install.ps1` convergence (P2)**: an existing `[mcp_servers.ff]` table is replaced in place with the current install path (other tables and content preserved), and Claude/Codex configs are re-read after writing to verify the `ff` command path; also upserts the `ff` row in CC Switch's SQLite `mcp_servers` table with `enabled_codex = 1` (preserving existing enabled flags and other rows, verified read-back) via Python's sqlite3 — controlled by `-SkipCcSwitch` / `-CcSwitchDb`.
- **`chrono` removed (P3)**: `tstr` and `parse_since` now use the Win32 time-zone APIs (`SystemTimeToTzSpecificLocalTime` / `TzSpecificLocalTimeToSystemTime`; pure-UTC fallback on non-Windows), clearing RUSTSEC-2026-0543 (unmaintained) and dropping the dependency.
- **Tests**: `tests/test_ffr.py` is now 69 checks, adding regressions for the >32 MiB binary cross-chunk regex, MCP oversized request line / batch-array rejection / call-count cap / result & batch byte caps / async `watch` / cancellation of `watch` and `run` / streaming `fetch`, local-time formatting and `--since` parsing, and `install.ps1` convergence + CC Switch upsert.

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
