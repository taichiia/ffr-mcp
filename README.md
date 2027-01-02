# ffr-mcp — give your AI the Windows host

**English** | [简体中文](README.zh-CN.md)

[![CI](https://github.com/taichiia/ffr-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/taichiia/ffr-mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/taichiia/ffr-mcp?style=flat-square)](https://github.com/taichiia/ffr-mcp/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)
![Windows x64](https://img.shields.io/badge/platform-Windows%20x64-0078D4?style=flat-square)

**Fast file search + 37 native Windows host tools over MCP — running on the host, outside the agent sandbox, in one ~4 MB Rust exe with ~10 ms startup and zero runtime.**

**Fast by design:** ~10 ms cold start, no shell spawn per call, streaming `grep`, single-pass `report`, SQLite snapshots — faster than the Windows native tool in 41 of 42 benchmark tasks, up to 163× (`systeminfo`) and 9–37× faster than PowerShell equivalents.

![ffr vs Windows native tools — hero chart: 41/42 tasks ≥ native, up to 163× (systeminfo), selected speed-ups](docs/benchmark-hero.png)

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

## Why ffr

- **Fast by design**: native Rust/Win32, ~10 ms cold start — no interpreter, no PowerShell/cmd spawn per call. Streaming `grep` (no mmap, bounded batches), single-pass `report`, reverse-window `read --tail`, SQLite `index`/`query`/`diff` snapshots, and `--budget`/`--state` pause & resume for huge trees.
- **Real host access, outside the sandbox**: launched by your MCP client as a host process with your user token (not SYSTEM); Win32 APIs throughout (ReadDirectoryChangesW, NTFS USN journal, Restart Manager, Event Log, IP Helper, Shell). Things a sandbox normally blocks — screenshots, registry, services, Event Log, open-handle lookup, restarting apps — are ordinary typed tool calls.
- **One binary, 37 typed tools**: 14 read-only file/search tools + 22 host-side tools (`run`, `write`, registry, services, TCP ports, Event Log, windows, clipboard, screenshots, scheduled tasks, jobs, restart) + `update` (signed self-update with SHA-256 and optional Sigstore verification). No Python/Node runtime.
- **Built for agents**: TAB/JSON/JSONL/TSV output (`--fields` to trim tokens), stable exit codes, `batch` (up to 32 calls per MCP round trip), cancellable calls, 2 MiB result cap with explicit truncation markers, PID-reuse-safe job/restart handling.

| | Built-in filesystem MCP | Shell / PowerShell wrapper | **ffr-mcp** |
|---|---|---|---|
| File access | Read/write plus file-name search | Via shell commands | 14 typed tools: bounded `read`, atomic `write`, byte-exact patch, move/copy/delete |
| Content search & snapshots | No content grep or SQLite index | Depends on shell commands | Streaming `grep`, `find`, one-pass `report`, SQLite `index`/`diff`/`query` |
| Windows host actions | None | Commands/scripts with unstructured output | Typed registry, services, Event Log, TCP ports, handles, windows, clipboard, screenshots, jobs, restart |
| Runtime | Node.js | PowerShell / Python / Node | One ~4 MB Rust exe, no runtime |
| Startup | Runtime + script startup | Shell startup per call | ~10 ms |
| Interfaces | MCP only | Varies | MCP server + CLI + one-shot `call` |

## Performance

![ffr vs Windows native tools — speed-up chart (42 paired benchmarks, log scale)](docs/benchmark.png)

Selected results from the ffr 1.0.3 benchmarks (42 scenarios; median wall-clock, Windows 11 x64, AMD Ryzen 9 8940HX 16C/32T; baselines are the built-in Windows tools measured on the same machine in the same session; numbers vary by machine/workload; speed-up = baseline ÷ ffr):

| Task | ffr | Baseline | Speed-up |
|---|---:|---:|---:|
| `sysinfo` (system overview) | 21.4 ms | systeminfo.exe 3489.0 ms | **163×** |
| `read --tail` large file | 11.6 ms | PowerShell Get-Content -Tail 404.9 ms | **34.8×** |
| `report` (1.7k-file tree, one pass) | 18.1 ms | PowerShell Get-ChildItem 387.2 ms | **21.4×** |
| `svc --filter` (service filter) | 17.8 ms | PowerShell Get-Service 306.8 ms | **17.3×** |
| `eventlog --messages` (10 events) | 30.8 ms | PowerShell Get-WinEvent 374.8 ms | **12.2×** |
| `grep` 22 MB, regex `-i` | 24.1 ms | findstr 206.3 ms | **8.58×** |
| `ls` 1,500 files | 10.9 ms | cmd dir /b 25.8 ms | **2.36×** |
| `grep` 22 MB, literal | 19.4 ms | findstr 40.8 ms | **2.10×** |
| `du` (recursive size) | 14.2 ms | robocopy 29.2 ms | **2.05×** |
| `net --listen` (TCP endpoints) | 15.0 ms | netstat 24.5 ms | **1.63×** |

Startup is ~10 ms (`--version`) — faster than `findstr` with no arguments (14.2 ms here) and `cmd /c exit` (17.6 ms). The same chart covers `read --head`, `big`, `recent`, `find` and the 15k-file / 600-directory scale tree (e.g. `grep` 4.0–7.5× faster than `findstr` on multi-file trees, `du` 5.3× than `robocopy`, `find` 5.8× than `cmd dir /s`, `report`/`big`/`recent` 31–37× than PowerShell). **41/42 tasks ≥ native**; the only slower case is `svc --full` (0.98×), which also returns per-service start/path/account fields that `sc query state= all` does not. Measured on `main` at `7ebaa59` (reports `ff 1.0.3-rust`, includes the merged #4 index snapshot fix); the self-updater stays off the hot path.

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

## Host access & trust

`ffr.exe mcp` is started by your MCP client as a normal host process and is not confined to the agent's filesystem/network/process sandbox — the agent gets a direct **host link** to the real machine:

- **Your privileges, not SYSTEM**: tools run with your user token and integrity level, Windows ACLs still apply, and only `run --elevate` triggers UAC (`usn` needs an admin session).
- **No confirmation prompts**: the 14 file/search tools only inspect and index (`index` writes only the snapshot DB you pass); the 22 host-side tools can change the machine (run commands, write/patch files, kill/restart processes, manage scheduled tasks) and `update` replaces `ffr.exe` from a verified release — the same trust as running a script yourself. Enable `ff` as you would a local automation tool. Built-in guardrails: `dry_run`, Recycle Bin `trash`, atomic writes, PID + creation-time checks, critical-process refusal, bounded resources, timeouts and cancellation.
- **Works alongside sandboxed agents**: Claude Desktop, Claude Code, Codex and other MCP clients launch the server locally; the agent keeps its sandboxed tools and calls `ff` only when it needs real host reach or fast Windows-native operations.

## Tools (37)

Exact limits and edge-case behaviour: [docs/SAFETY.md](docs/SAFETY.md).

### File & search — read-only (14)

| Tool | What it does |
|---|---|
| `ls` | List a directory (names + kinds); `long` adds size/mtime, `sort`, `reverse`, `limit`. No stat by default. |
| `stat` | Size / mtime / existence of one or more paths. |
| `du` | Recursive directory size (bytes + file count): `depth`, `top`, `db`, `budget`/`state`. |
| `report` | One-pass tree health report: totals, top dirs, biggest files, recent files, age histogram. |
| `big` | Largest files under a tree (optional `hours` recency filter). |
| `recent` | Files modified in the last N hours / since a date. |
| `find` | Find files/dirs by name glob, size or age; `detail` gives stat rows. |
| `grep` | Regex/literal content search → `path:line:text`: `ignore_case`, `files_only`, `max`, `binary`, `max_file_size_mb` (default 64). Streams; no mmap. |
| `read` | Print file lines: `head` / `tail` (bounded backward scan for large files) / `start`+`lines` / `all`; `number` adds line numbers. |
| `index` | Scan a tree once into a SQLite snapshot (`db`); `exclude` prunes directories (repeatable glob). |
| `diff` | Compare two index snapshots: added / removed / grew / shrank. |
| `query` | Read-only SQL on an index. Tables `entries(path, kind, size, mtime)`, `meta(k, v)`; `timeout`. |
| `watch` | Windows: `ReadDirectoryChangesW` for N seconds; lists files that grew. |
| `usn` | Windows (admin): NTFS USN journal changes since a time, resolved to full paths. |

### Host-side actions (22)

| Tool | What it does |
|---|---|
| `run` | Run a host process, capture stdout/stderr/exit code: `shell` none\|sh\|bash\|cmd\|ps\|pwsh, `cwd`, `timeout` (kills the whole process tree), `stdin` / `stdin_file`, `env`, `max_bytes`, `elevate` (UAC), `json`. |
| `write` | Write / append / patch a file: `text` or `stdin_file`, `append`, `mkdirs`; patch `old` + `new` (+ `all`) is byte-exact; atomic except `append`; `dry_run`. |
| `cp` | Copy files/directories: `paths=[SRC..., DST]`, `recursive`, `dry_run`. |
| `mv` | Move/rename: `paths=[SRC..., DST]`; never overwrites without `force`; `dry_run`. |
| `rm` | Delete files/directories: `recursive`, `trash` (Recycle Bin), `dry_run`. |
| `mkdir` | Create directories: `parents`, `dry_run`. |
| `touch` | Create empty files or bump mtime. |
| `reg` | Read the registry: key, `value`, `max`. |
| `eventlog` | Read the Windows Event Log: `log`, `max` (1..10000, default 50), `level`, `event_id`, `since`, `messages`. |
| `svc` | Windows services (`filter`, `state`, `running`, `json`), startup items (`startup`), or `full` to add start/path/account. |
| `net` | TCP listeners + connections with owning process (IPv4 and IPv6; `listen`, `pid`). |
| `sysinfo` | Host summary: hostname, CPU, memory, disks, screen size, uptime, pid, elevation. |
| `handles` | Which processes hold a file/dir open (Restart Manager). |
| `windows` | Top-level windows: hwnd, pid, process, title, class, visible, rect; `all`, `filter`. |
| `clip` | Read clipboard text, or set it (`set`, `set_file`). |
| `screen` | Capture the desktop to a PNG (`out`, default `%TEMP%\ff-screen-<ns>.png`). |
| `schedule` | Windows scheduled tasks named `ff-<name>`: `list` / `add` (`at`, `cmd`, `daily`, `date`) / `del`. |
| `open` | Open a file, folder or URL with the default program (ShellExecute). |
| `fetch` | HTTP(S) request via the host's curl (`out`, `timeout`, `header`); http/https only, ignores `~/.curlrc`. |
| `job` | Background jobs: `start` (`cmd`, `name`, `cwd`, `shell`), `list`, `logs` (streaming; `tail`, `err`), `stop` (PID-reuse-safe tree kill), `clean`. |
| `batch` | Run several tool calls in one round trip: `calls=[{tool, args}, ...]`. |
| `restart` | Kill processes by `name` or `pid`, then delay-relaunch the main instance (`wait` seconds) with its original command line; `relaunch=false`, `dry_run`; critical processes refused. |

### Self-update (1)

| Tool | What it does |
|---|---|
| `update` | Self-update from the latest GitHub release: MCP `action` = `check` / `apply` (default) / `status` / `auto`, with `sigstore`, `force`, `timeout`, `json`; CLI flags in [Self-update & Sigstore verification](#self-update--sigstore-verification). |

## One-click deploy (Windows)

From a clone of this repo (PowerShell):

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

The script will:

1. build `ffr.exe` with `cargo build --locked --release` if needed, or reuse an existing binary / the installed copy (both are validated by running `--version`: exit code 0 and `ff <version>` output),
2. install it to `%LOCALAPPDATA%\Programs\ffr\ffr.exe` (verifying the copied SHA-256) and add that folder to the user PATH,
3. register the `ff` MCP server in Claude Desktop's `claude_desktop_config.json`, Codex's `~/.codex/config.toml` (TOML-safe edit, re-parsed and verified with `tomllib`) and CC Switch's `mcp_servers` table with `enabled_codex = 1`. A harness that is not installed (no Claude Desktop config dir, no `~/.codex`, no `~/.cc-switch/cc-switch.db`) is skipped with a notice and exit code 0; explicit `-ClaudeConfig` / `-CodexConfig` / `-CcSwitchDb` paths must exist, and a target that exists but cannot be updated is still an error. `-RequireClaude` / `-RequireCodex` / `-RequireCcSwitch` (or `-Strict` for all three) turn a missing harness back into an error; `-PromptMissing` asks `Skip? [Y/n]` (default Y). Existing files are backed up as `*.bak-<timestamp>`; an existing `[mcp_servers.ff]` table is updated in place (extra keys, sub-tables and comments preserved); other MCP servers and CC Switch rows are left untouched.

Python 3.11+ (with `sqlite3` and `tomllib`) is required only for steps that actually edit Codex's config or CC Switch's database — when both are absent or skipped, the installer never looks for Python. If a target exists and Python is missing, the installer fails and suggests installing Python 3.11+ or passing `-SkipCodex` / `-SkipCcSwitch`.

The installer also looks for a `cosign` binary (`FFR_COSIGN` or PATH) and prints a notice when none is found — `ffr update` then verifies SHA-256 only and records `sigstore: skipped`. Pass `-InstallCosign` to install cosign for you (winget package `Sigstore.Cosign` when winget is available, otherwise the official `cosign-windows-amd64.exe` checked against `cosign_checksums.txt`, placed in `%LOCALAPPDATA%\Programs\cosign` on PATH); `ffr update` then verifies the release signature automatically.

Then restart Claude Desktop / Codex / CC Switch to load the server.

Options: `-Exe <path>` (use this binary), `-NoBuild`, `-SkipClaude`, `-SkipCodex`, `-SkipCcSwitch`, `-SkipPath`, `-InstallDir <dir>`, `-ClaudeConfig <file>`, `-CodexConfig <file>`, `-CcSwitchDb <file>`, `-RequireClaude`, `-RequireCodex`, `-RequireCcSwitch`, `-Strict`, `-PromptMissing`, `-InstallCosign`. More installer details: [docs/SAFETY.md](docs/SAFETY.md#installer-installps1).

<details>
<summary>Deploy prompt (paste to your AI agent)</summary>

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
   with a notice (exit code 0); add -Strict to make all three mandatory; add -InstallCosign to install Sigstore cosign for signature-verified updates.
4. Verify the install output shows "ff 1.0.3-rust" (run: & "$env:LOCALAPPDATA\Programs\ffr\ffr.exe" --version),
   and that the configs contain mcpServers.ff / [mcp_servers.ff] with command ...\ffr.exe, args ["mcp"]
   (and CC Switch shows ff enabled for Codex).
5. When done, tell me to fully quit and restart Claude Desktop / Codex / CC Switch, then confirm the ff
   MCP server connected with 37 tools (a quick ls of any folder is enough to test).
```

</details>

## Self-update & Sigstore verification

Every release publishes a `latest.json` manifest, keyless Sigstore bundles (`ffr.exe.sigstore.json`, `ffr-mcp-<tag>-win64.zip.sigstore.json`) and GitHub build provenance. The updater is built in — no separate update service, no extra dependencies — and never touches CLI startup or tool hot paths:

```powershell
ffr update --check      # fetch latest.json and show current/latest/size/SHA-256/URLs (changes nothing)
ffr update              # download, verify size + SHA-256 (+ Sigstore when cosign is available), swap the exe
ffr update --sigstore   # same, but require cosign verification (fails if cosign is missing or verification fails)
ffr update --status     # show cached state and the last update result
ffr update --auto on    # opt in to automatic updates (off by default); --auto off disables
ffr update --force      # reinstall even when versions match
```

- **Safe swap**: the manifest must name a bare exe filename, size is bounded (≤64 MiB), and size + SHA-256 are verified before the current binary is touched. The old binary stays as `ffr.exe.bak-<old-sha8>`; the new one is staged beside it and renamed into place (rolled back on failure). State lives in `%LOCALAPPDATA%\ffr\update.json` (override `FFR_UPDATE_STATE`), guarded by a lock. Downloads use the system `curl.exe`, honour the Windows system proxy (`HTTPS_PROXY`/`ALL_PROXY`) and pass `--ssl-no-revoke` while still validating TLS.
- **Sigstore**: when `cosign` is available (`FFR_COSIGN` or `PATH`), the exe's `.sigstore.json` bundle is verified against this repository's release workflow identity (`https://github.com/taichiia/ffr-mcp/.github/workflows/release.yml@refs/tags/v*`, issuer `https://token.actions.githubusercontent.com`); `--sigstore` makes it mandatory. Without cosign, SHA-256 still runs and the result records `skipped`. `install.ps1 -InstallCosign` installs cosign (winget package `Sigstore.Cosign`, or the checksum-verified GitHub release binary) when it is missing.
- **Background checks & MCP tool**: `ffr mcp` checks the manifest at most once per 24 h (4 s after startup, stderr notice only; opt out with `FFR_NO_UPDATE_CHECK=1`) — auto-apply is opt-in (`ffr update --auto on` or `FFR_AUTO_UPDATE=1`). The MCP `update` tool exposes the same actions. `FFR_UPDATE_BASE_URL` points at a mirror (`https://`, or localhost http for tests). An update replaces the exe on disk; restart your MCP client to load it.

<details>
<summary>Manual verification of a downloaded release</summary>

```powershell
cosign verify-blob --bundle ffr.exe.sigstore.json `
  --certificate-identity-regexp '^https://github\.com/taichiia/ffr-mcp/\.github/workflows/release\.yml@refs/tags/v[0-9]' `
  --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' ffr.exe
(Get-FileHash .\ffr.exe -Algorithm SHA256).Hash.ToLower() -eq ((Get-Content .\ffr.exe.sha256) -split '\s+')[0]
gh attestation verify ffr.exe --repo taichiia/ffr-mcp
```

</details>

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

## Requirements & build

- **Windows 10/11 x64** (primary target). The CLI file/search tools also compile on Unix; host-side tools are Windows-only and answer "Windows only" elsewhere.
- **Run**: no runtime — one ~4 MB exe.
- **Build**: Rust stable (tested with 1.98) and the MSVC linker (VS 2022 Build Tools) for the `x86_64-pc-windows-msvc` target.
- **Tests**: Python 3.11+ (uses `tomllib`; missing it exits with a clear error).

```powershell
cargo build --locked --release --target x86_64-pc-windows-msvc
# -> target\x86_64-pc-windows-msvc\release\ffr.exe
```

`--locked` builds exactly the dependency versions pinned in `Cargo.lock`. Release binaries are not Authenticode-signed, so SmartScreen may warn; each release ships SHA-256 checksums, keyless Sigstore bundles and GitHub build provenance (see [Self-update & Sigstore verification](#self-update--sigstore-verification)). `.cargo/config.toml` adds MSVC `/DELAYLOAD` linker args for 8 host-only DLLs, cutting startup from ~17 ms to ~10 ms with no behaviour change; delete it for plain linking.

## Safety & behaviour notes

- **No confirmation prompts**: host-side tools run with your user privileges, like any script you run. Be deliberate with `rm`, `mv`, `write`.
- `rm` is permanent unless `trash=true`; `mv` never overwrites silently (needs `force`); `write` patches are byte-exact and atomic (except `append`); `--state` files are magic-tagged and refuse to overwrite anything else.
- Long work is bounded and cancellable: `grep`/`read` stream and cap lines at 4 MiB; `read --tail` scans backward in a bounded window; `query` has a timeout and cell/output caps; `--budget`/`--state` pause and resume scans; device/pipe paths are rejected.
- MCP stdio limits: request lines ≤ 1 MiB, result text ≤ 2 MiB (explicit truncation marker), `batch` ≤ 32 calls sharing that budget, ≤ 8 concurrent `tools/call`; `notifications/cancelled` stops a running `watch`/`run`/`fetch`, and stdin EOF cleans up child process trees.
- `update` only fetches from `https://` (localhost http for tests), validates the manifest, size and SHA-256 before replacing `ffr.exe`, keeps a backup, and never auto-applies unless opted in.

The full list — per-tool bounds, state/device-path rules, Job Object and EOF-cleanup behaviour, MCP protocol details and `install.ps1` internals — is in **[docs/SAFETY.md](docs/SAFETY.md)**.

## Tests

```powershell
python tests/test_ffr.py target\x86_64-pc-windows-msvc\release\ffr.exe
```

166 checks covering MCP protocol negotiation and hardening (byte caps, truncation, cancellation, stdin-EOF cleanup), filesystem safety regressions, installer convergence and skip/require behaviour, self-update, and an FFI smoke pass. Needs a Windows desktop session; no admin rights required. The full list lives in [tests/test_ffr.py](tests/test_ffr.py) and the [CHANGELOG](CHANGELOG.md).

## Keywords / topics

`mcp` · `mcp-server` · `model-context-protocol` · `claude` · `claude-desktop` · `claude-code` · `codex` · `windows` · `rust` · `file-search` · `grep` · `filesystem` · `desktop-automation` · `ai-agents` · `tool-use` · `cli`

## License

[MIT](LICENSE)
