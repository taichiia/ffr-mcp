# ffr-mcp — give your AI the Windows host

**English** | [简体中文](README.zh-CN.md)

[![CI](https://github.com/taichiia/ffr-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/taichiia/ffr-mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/taichiia/ffr-mcp?style=flat-square)](https://github.com/taichiia/ffr-mcp/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)
![Windows x64](https://img.shields.io/badge/platform-Windows%20x64-0078D4?style=flat-square)

**Fast file search + 37 native Windows host tools over MCP — running on the host, outside the agent sandbox, in one ~4 MB Rust exe with ~10 ms startup and zero runtime.**

**Fast by design:** ~10 ms cold start, no shell spawn per call, streaming `grep`, single-pass `report`, SQLite snapshots — faster than the Windows native tool in 41 of 42 benchmark tasks, up to 181× (`systeminfo`) and 9–34× faster than PowerShell equivalents.

![ffr 3.3.1 vs Windows native tools — hero chart: 41/42 tasks ≥ native, up to 181× (systeminfo), selected speed-ups](docs/benchmark-hero.png)

`ffr-mcp` is a stdio MCP server and CLI for Claude Desktop, Claude Code, Codex and any MCP-capable client. Your MCP client launches it as a host process, giving the agent a direct link outside its sandbox to real files, processes and Windows APIs. Search files (`grep`, `find`, `report`, SQLite `index`/`query`/`diff`), act on the host (`run`, registry, services, Event Log, TCP ports, windows, clipboard, screenshots, jobs, app restart) and self-update from signed releases (`ffr update`, SHA-256 + optional Sigstore) from one native Win32 binary. No Python, Node or Electron runtime.

![ffr-mcp terminal demo — real ffr output for --version, grep, report, query and run](docs/demo.gif)

## Quick start (3 steps)

1. **Get `ffr.exe`.** Download the standalone binary from [Releases](https://github.com/taichiia/ffr-mcp/releases/latest) — or grab the zip with `install.ps1` included. Optional PowerShell download + SHA-256 check:

    ```powershell
    Invoke-WebRequest -UseBasicParsing https://github.com/taichiia/ffr-mcp/releases/latest/download/ffr.exe -OutFile ffr.exe
    Invoke-WebRequest -UseBasicParsing https://github.com/taichiia/ffr-mcp/releases/latest/download/ffr.exe.sha256 -OutFile ffr.exe.sha256
    (Get-FileHash .\ffr.exe -Algorithm SHA256).Hash.ToLower() -eq ((Get-Content .\ffr.exe.sha256) -split '\s+')[0]
    ```

2. **Add it to your MCP client.** Claude Desktop (`claude_desktop_config.json`):

    ```json
    {
      "mcpServers": {
        "ff": { "command": "C:\\path\\to\\ffr.exe", "args": ["mcp"] }
      }
    }
    ```

    Codex (`~/.codex/config.toml`) or another TOML-config client:

    ```toml
    [mcp_servers.ff]
    command = 'C:\path\to\ffr.exe'
    args = ["mcp"]
    ```

3. **Restart the app and ask.** For example: *"Use ff to find what is eating disk space in C:\logs and show the biggest files."*

`ffr.exe` needs no Rust, Python, Node or runtime. Want the installer to copy it to `%LOCALAPPDATA%\Programs\ffr`, update `PATH`, and wire up Claude Desktop, Codex and CC Switch? See [One-click deploy](#one-click-deploy-windows) below (harnesses that are not installed are skipped; Python 3.11+ is needed only for the Codex/CC Switch steps when those targets exist).

## Performance & efficiency

Built so every agent call is fast, cheap and bounded — not just to win a micro-benchmark.

- **Fast startup, no shell tax**: native Rust/Win32, ~10 ms cold start; no interpreter or runtime boot, and no PowerShell/cmd spawn per operation. Compared with running PowerShell for each file task, that removes hundreds of milliseconds to seconds of overhead per tool call.
- **Measured speed**: `sysinfo` 181× faster than `systeminfo`, large-file `read --tail` 33×, `read --head` 23×, `report`/`big`/`recent` 24–34× faster than PowerShell, `svc --filter` 17× and `eventlog --messages` 9× faster than PowerShell, case-insensitive regex `grep` on a 22 MB file 9.9× faster than `findstr`, and 3.9–5.8× faster on a 15k-file tree vs `robocopy`/`cmd dir`/`findstr` (42-scenario chart and baseline notes in **Performance highlights** below; measured on a Ryzen 9 8940HX, gains vary by workload; the only slower case is `svc --full`, 0.92×, which queries per-service config fields that `sc query state= all` does not).
- **Streaming, single-pass, bounded**: `grep` emits rows as it scans (serial path); its parallel path buffers only a bounded ordered batch (≤16 MiB, per-file cap 8 MiB, longer output falls back to serial streaming), no mmap, and respects `max_file_size_mb` (default 64 MiB; unlimited is rejected for binary + regex); `report` walks a tree once instead of five scans; large `read --tail` scans backward in a bounded window; over-long lines are capped with markers.
- **Index once, query instantly**: SQLite `index` snapshots make repeated `du --db`, `big --db`, `recent --db`, `find --db` and SQL `query` instant; `diff` compares two snapshots without rescanning the tree.
- **Efficient in the agent loop**: `batch` packs up to 32 tool calls into one MCP round trip; compact TAB output plus `--json`/`--jsonl`/`--tsv`/`--fields` controls token use; results are capped at 2 MiB with explicit truncation markers; `report` replaces multiple stat passes; per-query timeouts and `notifications/cancelled` stop runaway work.
- **Huge trees stay bounded**: `--budget`/`--state` pauses and resumes long scans, cancellation is checked during traversal, and `grep`/`read` stream instead of accumulating.

## Host access & permissions (outside the sandbox)

`ffr.exe mcp` is started by your MCP client as a normal host process and speaks MCP over stdio. It is not confined to the agent's filesystem/network/process sandbox, so the agent gets a direct **host link** to the real machine:

- **Real host files and Windows APIs**: operate on files, directories and ACLs your Windows account can reach; inspect processes, open handles, services, registry, Event Log, TCP endpoints, windows, clipboard and scheduled tasks; take screenshots and restart apps. Things a sandbox normally blocks — screenshots, registry, services, Event Log, open-handle lookup, terminating/relaunching apps — are ordinary tool calls here.
- **Your privileges, not SYSTEM**: actions run with your user token and integrity level. Windows ACLs still apply; `run --elevate` triggers UAC when elevation is requested (and `usn` requires an elevated/admin session) — everything else runs at your normal integrity level.
- **Explicit trust model**: the 14 file/search tools inspect and index data (`index` writes only the snapshot DB path you pass); the 22 host-side tools can change the machine (run commands, write/patch files, kill/restart processes, manage scheduled tasks), and `update` replaces the `ffr.exe` binary itself from a verified release — all with your privileges and **no confirmation prompt**, the same trust as running a script yourself. Enable `ff` as you would a local automation tool. Built-in guardrails: `dry_run`, Recycle Bin `trash`, atomic writes, PID + creation-time verification, critical-process refusal, bounded resources, timeouts and cancellation.
- **Works alongside sandboxed agents**: Claude Desktop, Claude Code, Codex and other MCP clients launch the server locally; the agent keeps its sandboxed tools and calls `ff` only when it needs real host reach or fast Windows-native operations.

## Real use cases

| Ask your agent | ffr tools it uses |
|---|---|
| "What is eating disk space on D:?" | `report`, `big`, `du --db`, `index` |
| "Which errors hit the app since last night?" | `eventlog --since ... --level 2 --messages` |
| "Which process is holding `C:\data\app.db` open?" | `handles` → `run` / `restart` |
| "Who is listening on port 8080?" | `net --listen`, `svc`, `run` |
| "Find every TODO in this repo and patch the config." | `grep`, `read`, `write --old --new` |
| "Restart the frozen app when I'm done." | `restart` (creation-time verified, delayed relaunch) |
| "Capture what is on screen and list open windows." | `screen`, `windows`, `clip` |

## Why ffr

- **Fast by design**: ~10 ms process startup, streaming `grep`, single-pass `report`, SQLite snapshots (`index`/`query`/`diff`), reverse-chunk log tails, bounded memory. See the [benchmark chart](docs/benchmark.png).
- **Real host access, outside the sandbox**: launched by your MCP client on the host; Win32 APIs throughout (ReadDirectoryChangesW, NTFS USN journal, Restart Manager, Event Log, IP Helper, Shell) — no PowerShell spawn per file, no Python/Node runtime.
- **One binary, 37 typed tools**: 14 read-only file/search tools + 22 host-side tools (`run`, `write`, registry, services, TCP table, Event Log, windows, clipboard, screenshots, scheduled tasks, background jobs, app restart) + `update` (signed self-update with SHA-256 and optional Sigstore verification).
- **Built for agents**: TAB/JSON/JSONL/TSV output, stable exit codes, `batch`, cancellable calls, 2 MiB result cap, `--budget`/`--state` pause/resume, and PID-reuse-safe job/restart handling.

## How it compares

| | Built-in filesystem MCP | Shell / PowerShell wrapper | **ffr-mcp** |
|---|---|---|---|
| File access | Read/write plus file-name search | Via shell commands | 14 typed tools: bounded `read`, atomic `write`, byte-exact patch, move/copy/delete |
| Content search & snapshots | No content grep or SQLite index | Depends on shell commands | Streaming `grep`, `find`, one-pass `report`, SQLite `index`/`diff`/`query` |
| Windows host actions | None | Commands/scripts with unstructured output | Typed registry, services, Event Log, TCP ports, handles, windows, clipboard, screenshots, jobs, restart |
| Runtime | Node.js | PowerShell / Python / Node | One ~4 MB Rust exe, no runtime |
| Startup | Runtime + script startup | Shell startup per call | ~10 ms |
| Interfaces | MCP only | Varies | MCP server + CLI + one-shot `call` |

## Requirements

- **Windows 10/11 x64** (primary target). The CLI file/search tools also compile on Unix; host-side tools are Windows-only and answer "Windows only" elsewhere.
- **Build**: Rust stable (tested with 1.98) and the MSVC linker (VS 2022 Build Tools) for the `x86_64-pc-windows-msvc` target.
- **Tests**: Python 3.11+ (uses `tomllib`; missing it exits with a clear error).

## Build

```powershell
cargo build --locked --release --target x86_64-pc-windows-msvc
# -> target\x86_64-pc-windows-msvc\release\ffr.exe
```

`--locked` builds exactly the dependency versions pinned in `Cargo.lock`. Release binaries are not Authenticode-signed (no signing certificate), so Windows SmartScreen may still warn; each release ships SHA-256 checksums, keyless Sigstore bundles and GitHub build provenance (see **Self-update & Sigstore verification** below), and `ffr update` verifies them.

`.cargo/config.toml` adds MSVC `/DELAYLOAD` linker args for 8 host-only DLLs (`SHELL32`, `wevtapi`, `ADVAPI32`, `IPHLPAPI`, `USER32`, `RstrtMgr`, `GDI32`, `bcryptprimitives` + `delayimp.lib`): they are loaded on first use, cutting process startup from ~17 ms to ~10 ms with no behaviour change. Delete that file if you prefer plain linking.

## One-click deploy (Windows)

From a clone of this repo (PowerShell):

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

The script will:

1. build `ffr.exe` with `cargo build --locked --release` if needed, or reuse an existing binary / the installed copy (both are validated by running `--version`: exit code 0 and `ff <version>` output),
2. install it to `%LOCALAPPDATA%\Programs\ffr\ffr.exe` (verifying the copied SHA-256) and add that folder to the user PATH,
3. register the `ff` MCP server in Claude Desktop's `claude_desktop_config.json`, Codex's `~/.codex/config.toml` (edited by `install_helper.py` with a TOML table scanner and verified by re-parsing with `tomllib`) and CC Switch's `mcp_servers` table with `enabled_codex = 1`. A harness that is not installed (no Claude Desktop config dir, no `~/.codex`, no `~/.cc-switch/cc-switch.db`) is skipped with a `... not found - skipped` notice and the installer still exits 0; a target that exists but cannot be updated (DB without `enabled_codex`, failed write or read-back) is always an error, and an explicit `-ClaudeConfig` / `-CodexConfig` / `-CcSwitchDb` path must exist. Pass `-RequireClaude` / `-RequireCodex` / `-RequireCcSwitch` (or `-Strict` for all three) to turn a missing harness back into an error, or `-PromptMissing` to be asked `Skip? [Y/n]` (default Y). Existing files are backed up as `*.bak-<timestamp>` (unique suffix if that name already exists); an existing `[mcp_servers.ff]` table is updated in place (extra keys, sub-tables and comments preserved); other MCP servers and CC Switch rows are left untouched.

Python 3.11+ (with `sqlite3` and `tomllib`) is required only for steps that actually edit Codex's config or CC Switch's database — when both are absent or skipped, the installer never looks for Python. If a target exists and Python is missing, the installer fails and suggests installing Python 3.11+ or passing `-SkipCodex` / `-SkipCcSwitch`.

Then restart Claude Desktop / Codex / CC Switch to load the server.

Options: `-Exe <path>` (use this binary), `-NoBuild`, `-SkipClaude`, `-SkipCodex`, `-SkipCcSwitch`, `-SkipPath`, `-InstallDir <dir>`, `-ClaudeConfig <file>`, `-CodexConfig <file>`, `-CcSwitchDb <file>`, `-RequireClaude`, `-RequireCodex`, `-RequireCcSwitch`, `-Strict`, `-PromptMissing`.

### Deploy prompt (paste to your AI agent)

If your agent can run shell commands, just give it this prompt:

```text
Deploy the ffr MCP server on this Windows machine.
1. If you have the ffr repo checked out, cd into it; if not, ask me for the local path (or clone it).
2. Build if needed: cargo build --locked --release --target x86_64-pc-windows-msvc
   (if cargo is missing, install Rust from https://rustup.rs plus VS Build Tools first).
3. Run: powershell -ExecutionPolicy Bypass -File .\install.ps1
   It installs to %LOCALAPPDATA%\Programs\ffr\ffr.exe, adds it to PATH, and merges the "ff" server
   into Claude Desktop's claude_desktop_config.json, ~\.codex\config.toml and CC Switch's mcp_servers
   table (existing configs are backed up first; an existing [mcp_servers.ff] block is updated to the
   new path; do not remove or modify other MCP servers). Harnesses that are not installed are skipped
   with a notice (exit code 0); add -Strict to make all three mandatory.
4. Verify the install output shows "ff 3.4.0-rust" (run: & "$env:LOCALAPPDATA\Programs\ffr\ffr.exe" --version),
   and that the configs contain mcpServers.ff / [mcp_servers.ff] with command ...\ffr.exe, args ["mcp"]
   (and CC Switch shows ff enabled for Codex).
5. When done, tell me to fully quit and restart Claude Desktop / Codex / CC Switch, then confirm the ff
   MCP server connected with 37 tools (a quick ls of any folder is enough to test).
```

## Use as an MCP server

`ffr.exe mcp` speaks MCP over stdio (newline-delimited JSON-RPC 2.0). `initialize` negotiates one of the supported protocol versions (`2026-07-28`, `2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`; anything else gets `2025-03-26`). Tools are served via `tools/list` / `tools/call`. Each stdin line is capped at 1 MiB (oversized lines get a `-32600` error and the server keeps running); one tool result text is capped at 2 MiB with an explicit truncation marker; `batch` allows up to 32 calls sharing that 2 MiB budget. `tools/call` runs on a worker thread (up to 8 concurrent) so `ping` / `tools/list` stay responsive, and `notifications/cancelled` aborts a running `watch`, `run` or `fetch` (fetch's curl is terminated in both stdout and `out=FILE` modes), suppressing its response. On stdin EOF the server cancels all in-flight calls and waits up to 1 s for cleanup before exiting (Job Objects use `KILL_ON_JOB_CLOSE`, so child process trees die with the process). `batch` truncation happens inside each item's `text` field with explicit `truncated` booleans (per item and top level); tail space is reserved from each remaining item's actual serialized size, and control characters in tool names are replaced with `.` and names clipped, so the response stays valid JSON within 2 MiB. On startup the server also starts a detached update-check thread that sleeps 4 s, checks the release manifest at most once per 24 h, caches the result and prints one stderr notice if a newer version exists; it never blocks initialization or tool calls (opt out with `FFR_NO_UPDATE_CHECK=1`).

Claude Desktop (`claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "ff": { "command": "C:\\path\\to\\ffr.exe", "args": ["mcp"] }
  }
}
```

Codex / other TOML-config clients:

```toml
[mcp_servers.ff]
command = "ffr.exe"
args = ["mcp"]
```

## Self-update & Sigstore verification

Every release publishes a `latest.json` manifest, keyless Sigstore bundles (`ffr.exe.sigstore.json`, `ffr-mcp-<tag>-win64.zip.sigstore.json`) and GitHub build provenance. The updater is built in — no separate update service and no extra dependencies — and never touches CLI startup or tool hot paths:

```powershell
ffr update --check      # fetch latest.json and show current/latest/size/SHA-256/URLs (changes nothing)
ffr update              # download, verify size + SHA-256 (+ Sigstore when cosign is available), swap the exe
ffr update --sigstore   # same, but require cosign verification (fails if cosign is missing or verification fails)
ffr update --status     # show cached state and the last update result
ffr update --auto on    # opt in to automatic updates (off by default); --auto off disables
ffr update --force      # reinstall even when versions match
```

- **Safe swap**: only a basename exe filename from the manifest is accepted, sizes are bounded (≤64 MiB), and size + SHA-256 are verified before the current binary is touched. The old binary is kept as `ffr.exe.bak-<old-sha8>`, the new one is staged beside it and renamed into place (rolled back on failure). State lives in `%LOCALAPPDATA%\ffr\update.json` (override `FFR_UPDATE_STATE`), with a lock against concurrent updates. On Windows downloads use `%SystemRoot%\System32\curl.exe`, pick up the Windows system proxy (or `HTTPS_PROXY`/`ALL_PROXY`) and pass `--ssl-no-revoke` for restricted networks while still validating the TLS certificate chain.
- **Sigstore**: when `cosign` is available (`FFR_COSIGN` or `PATH`), `update` verifies the downloaded exe's `.sigstore.json` bundle against this repository's release workflow identity (`https://github.com/taichiia/ffr-mcp/.github/workflows/release.yml@refs/tags/v*`) and OIDC issuer `https://token.actions.githubusercontent.com`; `--sigstore` makes verification mandatory. Without cosign, SHA-256 verification still runs and the result records `skipped`.
- **MCP `update` tool**: `action` = `check` | `apply` (default) | `status` | `auto`, plus `sigstore`, `force`, `timeout`, `json`. Auto-apply from the background thread is opt-in (`ffr update --auto on` or `FFR_AUTO_UPDATE=1`); disable background checks with `FFR_NO_UPDATE_CHECK=1`. `FFR_UPDATE_BASE_URL` points the updater at a mirror (`https://`, or `http://localhost`/`127.0.0.1`/`[::1]` for tests). An update replaces the exe on disk; restart your MCP client to load the new version.

Manual verification of a downloaded release:

```powershell
cosign verify-blob --bundle ffr.exe.sigstore.json `
  --certificate-identity-regexp '^https://github\.com/taichiia/ffr-mcp/\.github/workflows/release\.yml@refs/tags/v[0-9]' `
  --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' ffr.exe
(Get-FileHash .\ffr.exe -Algorithm SHA256).Hash.ToLower() -eq ((Get-Content .\ffr.exe.sha256) -split '\s+')[0]
gh attestation verify ffr.exe --repo taichiia/ffr-mcp
```

Releases are not Authenticode-signed (no code-signing certificate), so SmartScreen may still warn on a fresh download; SHA-256 + Sigstore bind each asset to this repository's release workflow.

## CLI cheat sheet

```powershell
ffr --version
ffr ls C:\some\dir --long --sort size
ffr report D:\data --json
ffr find D:\data --name "*.log" --detail
ffr grep ERROR C:\logs --ignore-case --max 50
ffr read C:\logs\app.log --tail 200 -n
ffr index C:\Users --db C:\idx.sqlite --exclude node_modules --exclude .git
ffr du C:\Users --db C:\idx.sqlite -d 2
ffr diff C:\old.sqlite C:\new.sqlite --top 30
ffr query C:\idx.sqlite "SELECT path,size FROM entries WHERE kind=0 ORDER BY size DESC LIMIT 20"
ffr run --shell cmd --timeout 30 -- "dir C:\"
ffr job start -- python -m http.server 8000
ffr restart notepad
ffr call report '{"path":"D:\\data","budget":20}'
ffr update --check
ffr update
ffr tools
```

Output conventions: default is bare TAB-separated rows (no headers); `--json`, `--jsonl`, `--tsv` (+ `--fields a,b,c`) where sensible. Exit codes: `0` success, `1` error, `3` no match (find / grep / recent). Long scans accept `--budget SECONDS --state FILE` to pause and resume later.

## Performance highlights

![ffr 3.3.1 vs Windows native tools — speed-up chart (42 paired benchmarks, log scale)](docs/benchmark.png)

Selected results from the v3.3.1 benchmarks (42-scenario chart above; median wall-clock, Windows 11 x64, AMD Ryzen 9 8940HX 16C/32T; baselines are the built-in Windows tools measured on the same machine in the same session; numbers vary by machine/workload; speed-up = baseline ÷ ffr):

| Task | ffr | Baseline | Speed-up |
|---|---:|---:|---:|
| `sysinfo` (system overview) | 17.9 ms | systeminfo.exe 3232.1 ms | **181×** |
| `read --tail` large file | 11.3 ms | PowerShell Get-Content -Tail 368.7 ms | **32.5×** |
| `report` (1.7k-file tree, one pass) | 15.3 ms | PowerShell Get-ChildItem 378.7 ms | **24.8×** |
| `big` top-10 (1.7k-file tree) | 16.0 ms | PowerShell Get-ChildItem 378.8 ms | **23.7×** |
| `recent` top-10 (1.7k-file tree) | 15.3 ms | PowerShell Get-ChildItem 382.6 ms | **25.0×** |
| `read --head` large file | 10.8 ms | PowerShell Get-Content -TotalCount 246.8 ms | **22.9×** |
| `svc --filter` (service filter) | 14.1 ms | PowerShell Get-Service 241.7 ms | **17.1×** |
| `grep` 22 MB, regex `-i` | 21.2 ms | findstr 210.0 ms | **9.9×** |
| `eventlog --messages` (10 events) | 29.2 ms | PowerShell Get-WinEvent 267.3 ms | **9.2×** |
| `grep` 22 MB, literal | 19.5 ms | findstr 40.1 ms | **2.06×** |
| `ls` 1,500 files | 10.6 ms | cmd dir /b 23.9 ms | **2.25×** |
| `du` (recursive size) | 12.9 ms | robocopy 27.9 ms | **2.16×** |
| `net --listen` (TCP endpoints) | 11.9 ms | netstat 20.5 ms | **1.72×** |
| `find` (recursive search) | 14.3 ms | cmd dir /s 24.5 ms | **1.71×** |
| `grep` 30 log files | 10.5 ms | findstr 15.6 ms | **1.49×** |

Process startup is ~10 ms (`--version`) — faster than `findstr` with no arguments (15.4 ms here) and `cmd /c exit` (17.5 ms). The 15k-file / 600-directory scale tree is covered by the same chart: `grep` 3.9–5.8× faster than `findstr`, `du` 3.9× faster than `robocopy`, `find` 4.9× faster than `cmd dir /s`, and `report`/`big`/`recent` 26–34× faster than PowerShell. The only case slower than its native baseline is `svc --full` (0.92×), which also returns per-service start/path/account fields that `sc query state= all` does not. These benchmarks were measured on v3.3.1; v3.4.0 adds the self-updater off the hot path (it only runs for `ffr update*` or the MCP background thread after startup), so startup and tool timings are unchanged.

## Tools (37)

### File & search — read-only (14)

| Tool | What it does |
|---|---|
| `ls` | List a directory (names + kinds; `long` adds size/mtime; `sort name\|size\|time`, `reverse`, `limit`). No stat by default. |
| `stat` | Size/mtime/existence of one or more paths. |
| `du` | Recursive directory size (bytes + file count); `depth`, `top`, `db` (use an index), `budget`/`state`. |
| `report` | One-pass health report of a tree: totals, top dirs, biggest files, recent files, age histogram. |
| `big` | Largest files under a tree (optional `hours` recency filter). |
| `recent` | Files modified within the last N hours / since a date. |
| `find` | Find files/dirs by name glob, size, age; `detail` gives stat rows. |
| `grep` | Regex/literal search in files → `path:line:text`. `ignore_case`, `files_only`, `max`, `binary` (byte offset + printable snippet), `max_file_size_mb` (default 64; must be 0 = unlimited or a finite value ≤ 256 MiB, non-finite/>256 rejected; >32 MB text is streamed line-by-line, >32 MB binary + regex is scanned whole-file within a finite `max_file_size_mb`; unlimited is rejected for binary + regex; reads are bounded and re-checked; no mmap; lines >4 MiB are truncated with a marker and counted; device/pipe paths rejected; rows stream directly on the serial path; the parallel pool keeps at most a bounded ordered batch (16 MiB) in memory; dedupe set capped). |
| `read` | Print lines of a file: `head` / `tail` (large files scan backward in a bounded window) / `start`+`lines` / `all`; `number` adds line numbers. Lines >4 MiB are truncated with a marker; negative selectors and device/pipe paths are rejected. |
| `index` | Scan a tree once into a SQLite snapshot (`db`); `exclude` prunes directories (repeatable glob). Refuses to overwrite an existing non-index file; builds in a unique temp DB (cleaned on failure/cancel) and replaces atomically. |
| `diff` | Compare two index snapshots: added / removed / grew / shrank. |
| `query` | Read-only SQL on an index. Tables: `entries(path, kind, size, mtime)`, `meta(k, v)`. `timeout` seconds (default 30, 1..86400, cancellable via SQLite's progress handler); cells >1 MiB / output >64 MiB / limit >100000 are truncated and flagged. WAL indexes without `-wal` open `immutable=1` without creating sidecars. |
| `watch` | Windows: `ReadDirectoryChangesW` for N seconds; lists files that grew. |
| `usn` | Windows (admin): NTFS USN journal changes since a time, resolved to full paths. Bounded (100k records / 500k MFT paths / 30 s); EOF is success; `--since` is parsed before opening the volume. |

### Host-side actions (22)

| Tool | What it does |
|---|---|
| `run` | Run a host process and capture stdout/stderr/exit code. `shell` none\|sh\|bash\|cmd\|ps\|pwsh, `cwd`, `timeout` (kills the whole process tree on Windows), `stdin` (string) / `stdin_file`, `env` (`KEY=VALUE`), `max_bytes` per stream, `elevate` (UAC), `json`. |
| `write` | Write / append / patch a file. Content: `text` or `stdin_file`; `append`, `mkdirs`. Patch: `old` + `new` (+ `all`), **byte-exact** (binary safe); `new` is required (`new=""` deletes matched text), empty `old` is rejected; non-append writes are atomic. `dry_run`. |
| `cp` | Copy files/directories: `paths=[SRC..., DST]`, `recursive`, `dry_run`. Refuses to copy a directory into itself. |
| `mv` | Move/rename: `paths=[SRC..., DST]`. Refuses to overwrite an existing destination unless `force=true`; copy+delete fallback only on a real cross-volume error. `dry_run`. |
| `rm` | Delete files/directories: `recursive`, `trash` (Recycle Bin; requires a fixed volume with an available Recycle Bin, errors otherwise), `dry_run`. |
| `mkdir` | Create directories: `parents`, `dry_run`. |
| `touch` | Create empty files or bump mtime. |
| `reg` | Read the registry: key like `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run`; `value`, `max`. |
| `eventlog` | Read the Windows Event Log: `log`, `max` (1..10000; default 50), `level`, `event_id`, `since`, `messages`; cancellable. |
| `svc` | List Windows services (name, state, pid, display; `filter`, `state`, `running`, `json`) or startup items (`startup`). `full`: add start/path/account (one extra config query per service). |
| `net` | TCP listeners + connections with owning process (IPv4 and IPv6; `listen`, `pid`). |
| `sysinfo` | Host summary: hostname, CPU, memory, disks, screen size, uptime, pid, elevation. |
| `handles` | Which processes hold a file/dir open (Restart Manager). |
| `windows` | Top-level windows: hwnd, pid, process, title, class, visible, rect; `all`, `filter`. |
| `clip` | Read clipboard text, or set it (`set`, `set_file`). |
| `screen` | Capture the desktop to a PNG (`out`, default `%TEMP%\ff-screen-<ns>.png` with a unique nanosecond timestamp). |
| `schedule` | Windows scheduled tasks named `ff-<name>`: `list` / `add` (`at`, `cmd`, `daily`, `date`) / `del`. |
| `open` | Open a file, folder or URL with the default program (ShellExecute). |
| `fetch` | HTTP(S) request via the host's curl (`out`, `timeout`, `header`). `http://`/`https://` only, protocols restricted, max 10 redirects; curl runs with `-q` so `~/.curlrc` / `_curlrc` is ignored. |
| `job` | Background jobs: `start` (`cmd`, `name`, `cwd`, `shell`), `list`, `logs` (streams; `tail`, `err`), `stop` (verifies process creation time for every PID — PID-reuse safe — and kills the verified descendant tree), `clean`. Logs live in `%TEMP%\ffjobs`. |
| `batch` | Run several tool calls in one round trip: `calls=[{tool, args}, ...]` → `{"results": [{tool, ok, code, text}, ...]}`. |
| `restart` | Kill all processes matching `name` (e.g. `notepad`, `claude`, `codex`) or `pid`, then delay-relaunch the main instance (`wait` seconds, default 2) with its original command line; MSIX/Store apps are relaunched through `explorer.exe shell:AppsFolder\<AUMID>`. `relaunch=false` kills only; `dry_run` previews. Critical system processes (including PID 4 / `IsProcessCritical`), self and critical names are refused; the relaunch uses the verified absolute exe path via `lpApplicationName` (no CWD search). |

### Self-update (1)

| Tool | What it does |
|---|---|
| `update` | Self-update from the latest GitHub release. MCP: `action` = `check` / `apply` (default) / `status` / `auto`, with `sigstore`, `force`, `timeout`, `json`. CLI: `--check`, `--status`, `--auto on\|off`, `--force`, `--sigstore` (require cosign verification), `--base` (mirror; https or localhost http for tests), `--timeout`, `--json`. Uses the system curl, verifies size + SHA-256 (and Sigstore via cosign when available), backs up the old exe as `ffr.exe.bak-<sha8>`, and stores state in `%LOCALAPPDATA%\ffr\update.json`. See **Self-update & Sigstore verification**. |

## Safety & behaviour notes

- Host-side tools act **with your user privileges and without confirmation prompts** — same as any script you run. Be deliberate with `rm`, `mv`, `write`.
- `rm` is permanent unless `trash=true`; `mv` never overwrites silently (needs `force`).
- `watch --seconds`, `--budget` and `restart --wait` are bounds-checked (finite, 0..86400 / 0..3600).
- `write` patch mode requires `new` (`new=""` deletes the matched text) and rejects an empty `old`; writes (except `append`) go through a temp file and atomic replace. `rm --trash` refuses non-fixed volumes and drives without an available Recycle Bin.
- `--state` files are magic-tagged (`ff-state-v1`) and written atomically; `du`/`big`/`recent`/`find`/`report` refuse an explicit state path that is a directory or an existing non-state file. `find --limit` is bounded (0..100000). Device/pipe paths (`\\.\...`, `//./...`, reserved DOS names) are rejected by `read`, `ls` and `grep`.
- `read` and `grep` cap one line at 4 MiB (marker appended / counted) and reject negative selectors; large-file `read --tail` scans backward in a bounded window instead of loading the file, and `grep` streams rows without accumulating them.
- `query` runs with a timeout (`--timeout`, default 30 s, 1..86400) and is cancellable via SQLite's progress handler; cell values cap at 1 MiB, output around 64 MiB, `limit` at 100000, and truncation is reported (`truncated` in JSON plus a stderr note). Read-only WAL DBs without `-wal` open `immutable=1`, creating no `-wal`/`-shm` sidecars.
- `index` refuses to overwrite an existing non-index file, builds in a unique temp DB (cleaned on failure/cancel), and `db`-backed readers as well as `query`/`diff`/`job logs`/`usn`/`eventlog` check cancellation. `run --max-bytes` is 1..64 MiB (`0` rejected); `--elevate` passes argv/env/cwd directly to an `ffr __elevrun` helper (no cmd.exe re-parsing). `job stop` kills the verified descendant tree (creation time checked for every PID).
- `restart` reads image name and creation time from the same handle, checks critical processes (incl. PID 4), and relaunches the verified absolute exe path directly. `fetch` passes `-q` (ignores `~/.curlrc`); `usn` is bounded (100k records / 500k paths / 30 s, EOF is success); `eventlog max` is 1..10000; `screen` default names use a unique nanosecond timestamp; release binaries are not Authenticode-signed (verify the CI SHA-256, Sigstore bundle or build from source).
- `update` only fetches from an `https://` base (or `http://localhost`/`127.0.0.1`/`[::1]` for tests), validates the manifest exe name (basename only), size (1..64 MiB) and SHA-256 before replacing the binary, keeps `ffr.exe.bak-<sha8>`, and never auto-applies unless opted in (`--auto on` / `FFR_AUTO_UPDATE=1`). Background checks run at most once per 24 h and are disabled by `FFR_NO_UPDATE_CHECK=1`. Download the manifest/binary with the host's `curl.exe`; Sigstore verification requires an external `cosign` (`--sigstore` fails when missing).
- Over MCP, **`write stdin=true` and `run stdin="-"` are rejected** — host stdin is the JSON-RPC channel. (Both work in CLI mode.)
- `restart` of the app that hosts the current MCP session (e.g. `claude`) drops that session's connection; the relaunch is scheduled first, so the app comes back after `wait` seconds.
- `--elevate` on `run` triggers a UAC prompt; without it everything runs at the caller's integrity level.
- MCP stdio limits: request lines ≤ 1 MiB, result text ≤ 2 MiB (explicit truncation marker), ≤ 32 calls per `batch` (shared 2 MiB budget), ≤ 8 concurrent `tools/call`; `notifications/cancelled` stops a running `watch`/`run`.
- `grep` never memory-maps files (streams/reads instead), so a log rotated/truncated by another process cannot raise `EXCEPTION_IN_PAGE_ERROR` in the server.
- `run` and `fetch` (both stdout and `out=FILE` modes) spawn into Job Objects with `KILL_ON_JOB_CLOSE`; fetch's curl is terminated on cancellation (with a direct PID-terminate fallback if Job assignment fails), and closing MCP stdin cancels in-flight tools and waits up to 1 s for workers before exiting, so spawned processes are not left orphaned and a stuck tool cannot block shutdown.
- `install.ps1` validates every reused/installed binary (`--version` exit code 0 and `ff <version>` output) and compares SHA-256 after copying; backups get unique suffixes; PATH insertion normalizes case/quotes and bounds length; Claude JSON shape and Python discovery (3.11+, `tomllib`, `sqlite3`, `py -3` candidate) are checked. It never regex-edits TOML: `install_helper.py` scans top-level TOML table headers outside strings/comments, updates only the real `[mcp_servers.ff]` table (preserving extra keys, sub-tables and comments), reparses and compares the rest of the config, and writes atomically. A missing harness (no Claude Desktop dir, no `~/.codex`, no CC Switch DB) is skipped with a notice and exit code 0, without needing Python; explicit `-ClaudeConfig`/`-CodexConfig`/`-CcSwitchDb` paths must exist; an existing target that cannot be updated (DB without `enabled_codex`, missing Python 3.11+ for a needed edit, failed read-back) is still an error; `-RequireClaude`/`-RequireCodex`/`-RequireCcSwitch`/`-Strict` opt into fail-on-missing and `-PromptMissing` asks `Skip? [Y/n]` (default Y).

## Tests

```powershell
python tests/test_ffr.py target\x86_64-pc-windows-msvc\release\ffr.exe
```

146 checks: MCP protocol negotiation / tool schema / stdin guards, MCP hardening (oversized request line, result/batch byte caps, valid JSON + `truncated` flags for large batches, escaped-tool-name batch budget, async `watch`, `notifications/cancelled` for `watch`/`run`/`fetch`, stdin-EOF cleanup without orphaned `run` children or a hung `fetch` (stdout and `out=FILE` modes), streaming `fetch`), filesystem safety regressions (byte-exact patch, mv overwrite guard, cp self-inclusion, job PID-reuse guard, streaming logs), cwd-hijack, grep boundary/empty-pattern, >32 MB binary cross-chunk, unlimited-mode and huge/non-finite max-size rejection regressions, query read-only (ATTACH / VACUUM INTO), run tree-timeout, restart creation-time kill, time formatting / `--since` parsing, install.ps1 TOML-safe convergence + CC Switch upsert, skip-missing-harness default (no Python needed), `-Require*` / `-Strict` / `-PromptMissing`, and explicit-path checks, and an FFI smoke pass (sysinfo, svc, net, eventlog, handles, reg). Round-7 regressions cover state-file refusal/magic + pause/resume, write missing `--new` + atomicity, long-line/tail bounds and negative selectors, device-path rejection, `run` max_bytes=0 and direct elevated-helper argv/env/cwd, eventlog max bounds, index non-index refusal, WAL sidecar avoidance, query timeout/value cap/limit truncation, fetch `-q` ignoring `.curlrc`, MCP cancellation of runaway queries and `run` child trees, job descendant-tree kill, restart critical-process refusal, grep >32 MB binary literal `-i`, glob char classes, and installer Codex extra-key preservation + invalid-exe rejection. Performance-pass regressions cover `grep -i` literal chunk boundaries and mixed case, multi-file pooling (`--files-only`, `--max`, no-match), `find --limit` truncation, `du` parallel totals, and `svc` default vs `--full` (CLI and MCP). Self-update regressions cover `update --status`/`--auto on|off`, manifest check, apply with backup + replacement, up-to-date no-op and `--force`, SHA-256 mismatch abort, `--sigstore` gating (missing bundle / missing cosign), the MCP `update` tool and the background check thread. Needs a Windows desktop session; no admin rights required.

## Keywords / topics

`mcp` · `mcp-server` · `model-context-protocol` · `claude` · `claude-desktop` · `claude-code` · `codex` · `windows` · `rust` · `file-search` · `grep` · `filesystem` · `desktop-automation` · `ai-agents` · `tool-use` · `cli`

## License

[MIT](LICENSE)
