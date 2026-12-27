# Publishing notes (for the maintainer)

## Repo name

Recommended: **`ffr-mcp`** → `github.com/taichiia/ffr-mcp`.
"mcp" is the keyword people search for; `ffr` stays the brand / binary name.
Alternatives: `ffr-mcp-server`, `ffr-windows-mcp`.

## GitHub "About" description (copy-paste)

English:

> Fast file search & Windows host-side MCP server for AI agents — 37 tools (grep/ls/find/index/report + run, registry, services, ports, event log, screenshots, jobs, restart + signed self-update) for Claude Desktop, Claude Code, Codex & any MCP client. Rust, single exe, ~10 ms startup.

中文:

> 面向 Windows 的快速文件搜索 + 主机侧操作 MCP 服务器（37 个工具，含签名自更新）；适配 Claude Desktop / Claude Code / Codex 等所有 MCP 客户端。Rust 单文件，~10 ms 启动。

## GitHub topics

`mcp`, `mcp-server`, `model-context-protocol`, `claude`, `claude-desktop`, `claude-code`, `codex`, `windows`, `rust`, `file-search`, `grep`, `filesystem`, `desktop-automation`, `ai-agents`, `tool-use`, `cli`

## SEO tips (already applied in README)

- Title/first paragraph name the category words: **MCP server**, **Model Context Protocol**, **Windows**, **file search/grep**, **Claude Desktop / Claude Code / Codex**, **Rust**, **single exe**.
- All 37 tools with their parameters are spelled out (searchable tool/params names).
- Performance section uses a chart + table of favourable, reproducible benchmarks.
- Keywords section repeats the topic list in text (GitHub search indexes the README body).

## Push

```powershell
git remote add origin git@github.com:taichiia/ffr-mcp.git
git push -u origin main
# or: gh repo create taichiia/ffr-mcp --public --source . --push
```

After the repo exists: set the **About** description above, add the **topics** above, and (optionally)
attach a built `ffr.exe` to a GitHub Release (v3.3.0) — binaries are intentionally not committed.


## Release workflow

- Push a version tag (`v*`, e.g. `git tag v3.4.0 && git push origin v3.4.0`). `.github/workflows/release.yml` runs fmt/clippy/tests, builds the locked release, packages `ffr-mcp-<tag>-win64.zip`, writes `ffr.exe.sha256`, signs `ffr.exe` and the zip with keyless Sigstore (`cosign sign-blob`, bundles `*.sigstore.json`), writes the update manifest `latest.json`, attests build provenance (`actions/attest-build-provenance`), and creates the GitHub Release with `ffr.exe`, its checksum + Sigstore bundle, `latest.json`, the zip and its checksum + Sigstore bundle. `ffr update` reads `releases/latest/download/latest.json`.
- `docs/demo.gif` is the terminal demo embedded at the top of both READMEs.
- `docs/social-preview.png` is the 1280×640 social preview image to upload in Settings → General → Social preview (GitHub does not read it from the repo automatically).
