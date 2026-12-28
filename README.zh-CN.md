# ffr-mcp — 给你的 AI 一个 Windows 主机工具箱

[English](README.md) | **简体中文**

[![CI](https://github.com/taichiia/ffr-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/taichiia/ffr-mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/taichiia/ffr-mcp?style=flat-square)](https://github.com/taichiia/ffr-mcp/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)
![Windows x64](https://img.shields.io/badge/platform-Windows%20x64-0078D4?style=flat-square)

**快速文件搜索 + 37 个原生 Windows 主机工具，通过 MCP 暴露 —— 直接在宿主机（Agent 沙箱之外）运行，单个 ~4 MB Rust exe，~10 ms 启动，零运行时依赖。**

**性能速览：** ~10 ms 冷启动、无逐次 shell 启动开销、流式 `grep`、单遍 `report`、SQLite 快照 —— 42 项基准中 41 项快于 Windows 原生工具，最高快 181×（`systeminfo`），较 PowerShell 基线快 9–34×。

![ffr 3.3.1 对比 Windows 原生工具 — 精选加速比：42 项中 41 项快于原生，最高 181×（systeminfo）](docs/benchmark-hero.zh-CN.png)

`ffr-mcp` 是面向 Claude Desktop、Claude Code、Codex 以及所有支持 MCP 的客户端的 stdio MCP 服务器 + CLI。它由 MCP 客户端作为宿主机进程启动，为 Agent 提供一条沙箱之外、通往真实文件/进程/Windows API 的直连通道。一个原生 Win32 可执行文件即可搜索文件（`grep`、`find`、`report`、SQLite `index`/`query`/`diff`）、在主机上操作（`run`、注册表、服务、事件日志、TCP 端口、窗口、剪贴板、截图、后台任务、重启应用），并可从带签名的 Release 自更新（`ffr update`，SHA-256 + 可选 Sigstore 校验）。不需要 Python、Node 或 Electron 运行时。

![ffr-mcp 终端演示 —— --version、grep、report、query、run 的真实输出](docs/demo.gif)

## 快速开始（三步）

1. **获取 `ffr.exe`。** 从 [Releases](https://github.com/taichiia/ffr-mcp/releases/latest) 下载独立二进制，或下载包含 `install.ps1` 的 zip。可选：用 PowerShell 下载并校验 SHA-256：

    ```powershell
    Invoke-WebRequest -UseBasicParsing https://github.com/taichiia/ffr-mcp/releases/latest/download/ffr.exe -OutFile ffr.exe
    Invoke-WebRequest -UseBasicParsing https://github.com/taichiia/ffr-mcp/releases/latest/download/ffr.exe.sha256 -OutFile ffr.exe.sha256
    (Get-FileHash .\ffr.exe -Algorithm SHA256).Hash.ToLower() -eq ((Get-Content .\ffr.exe.sha256) -split '\s+')[0]
    ```

2. **写入 MCP 客户端配置。** Claude Desktop（`claude_desktop_config.json`）：

    ```json
    {
      "mcpServers": {
        "ff": { "command": "C:\\path\\to\\ffr.exe", "args": ["mcp"] }
      }
    }
    ```

    Codex（`~/.codex/config.toml`）或其他 TOML 客户端：

    ```toml
    [mcp_servers.ff]
    command = 'C:\path\to\ffr.exe'
    args = ["mcp"]
    ```

3. **重启应用并提问。** 例如：*“用 ff 看看 C:\logs 里什么占了磁盘，并列出最大的文件。”*

`ffr.exe` 本体不需要 Rust、Python、Node 或任何运行时。想用安装器把它复制到 `%LOCALAPPDATA%\Programs\ffr`、更新 `PATH` 并自动配置 Claude Desktop、Codex 和 CC Switch？请看下文的 **一键部署（Windows）**（未安装的 harness 会自动跳过；只有当 Codex/CC Switch 目标存在时才需要 Python 3.11+）。

## 性能与效率

目标是让每次 Agent 调用都更快、更省、更可控 —— 而不只是跑分。

- **启动快、无 shell 开销**：原生 Rust/Win32，~10 ms 冷启动；没有解释器/运行时启动，也不会每个文件操作都起一次 PowerShell。相比用 PowerShell 完成同样的文件任务，每次调用少几百毫秒到数秒开销。
- **实测速度**：`sysinfo` 比 `systeminfo` 快 181×，大日志 `read --tail` 快 33×、`read --head` 快 23×，`report`/`big`/`recent` 比 PowerShell 快 24–34×，`svc --filter` 快 17×、`eventlog --messages` 快 9×（均对 PowerShell），22 MB 文件不区分大小写正则 `grep` 比 `findstr` 快 9.9×，15k 文件树比 `robocopy`/`cmd dir`/`findstr` 快 3.9–5.8×（42 场景完整图与基线说明见下文 **性能亮点**；测试机 Ryzen 9 8940HX，收益因负载而异；唯一慢于原生的是 `svc --full` 0.92×，因为它额外查询了 `sc query state= all` 不查的每服务配置字段）。
- **流式、单遍、有界**：`grep` 串行路径边扫描边输出；并行路径只缓冲有界的有序批次（整批 ≤16 MiB、单文件上限 8 MiB，超限自动回退串行流式），不使用 mmap，并受 `max_file_size_mb` 限制（默认 64 MiB；二进制+正则不支持不限模式）；`report` 一次遍历替代五次扫描；大文件 `read --tail` 在有界窗口内反向扫描；超长行截断并加标记。
- **索引一次、查询即得**：SQLite `index` 快照让重复的 `du --db`、`big --db`、`recent --db`、`find --db` 与 SQL `query` 即时完成；`diff` 直接比较两份快照，不重扫目录。
- **对 Agent 调用循环高效**：`batch` 一次 MCP 往返最多打包 32 个工具调用；默认紧凑 TAB 输出，支持 `--json`/`--jsonl`/`--tsv`/`--fields` 控制 token 开销；结果超过 2 MiB 截断并带明确标记；`report` 一次 stat 给出多项结论；查询超时与 `notifications/cancelled` 可中止失控任务。
- **超大目录保持有界**：`--budget`/`--state` 断点续扫；遍历时周期性检查取消；`grep`/`read` 流式或有界批处理，不堆积内存。

## 主机访问与权限（沙箱之外）

`ffr.exe mcp` 由你的 MCP 客户端作为普通宿主机进程启动，通过 stdio 讲 MCP。它不受 Agent 的文件/网络/进程沙箱限制，因此 Agent 获得一条通往真实主机的**主机直连（host link）**：

- **真实主机文件与 Windows API**：在你的 Windows 账户权限范围内操作真实文件、目录与 ACL；查看进程、文件占用、服务、注册表、事件日志、TCP 端点、窗口、剪贴板与计划任务；截屏、重启应用。沙箱通常禁止的操作——截图、注册表、服务、事件日志、查看文件占用、结束/重拉应用——在这里都是普通工具调用。
- **使用你的权限，而非 SYSTEM**：工具以你的用户令牌与完整性级别运行；Windows ACL 仍然生效；只有显式使用 `run --elevate` 才触发 UAC（`usn` 需要管理员会话），其余按当前完整性级别运行。
- **明确的信任模型**：14 个文件/搜索工具以只读检查与索引为主（`index` 只写入你指定路径的快照库）；22 个主机侧工具可在你的权限下改变机器（执行命令、写/改文件、结束/重启进程、管理计划任务），`update` 则会用经过校验的 Release 替换 `ffr.exe` 本体 —— 全部**无确认提示**，和你自己运行脚本是同一级信任。启用 `ff` 应视作安装一个本地自动化工具；内置护栏包括 `dry_run`、`trash` 回收站删除、原子写入、PID + 创建时间核验、拒绝关键进程、资源上限、超时与取消。
- **与沙箱 Agent 并存**：Claude Desktop、Claude Code、Codex 等 MCP 客户端在本地启动该服务器；Agent 保留自己的沙箱工具，只在需要真实主机能力或原生 Windows 高速操作时调用 `ff`。

## 真实使用场景

| 你可以这样问 Agent | 用到的 ffr 工具 |
|---|---|
| “D 盘到底被什么占满了？” | `report`、`big`、`du --db`、`index` |
| “昨晚以来应用报了什么错？” | `eventlog --since ... --level 2 --messages` |
| “哪个进程占着 `C:\data\app.db`？” | `handles` → `run` / `restart` |
| “8080 端口是谁在监听？” | `net --listen`、`svc`、`run` |
| “找出仓库里所有 TODO，并改掉配置。” | `grep`、`read`、`write --old --new` |
| “干完活后把卡死的应用重启。” | `restart`（校验创建时间，延迟重拉） |
| “截屏，并列出当前打开的窗口。” | `screen`、`windows`、`clip` |

## 为什么选 ffr

- **快字优先**：~10 ms 启动、流式 `grep`、单遍 `report`、SQLite 快照（`index`/`query`/`diff`）、反向分块日志尾读、有界内存。见 [基准对比图](docs/benchmark.zh-CN.png)。
- **真实主机直连（沙箱之外）**：由 MCP 客户端在宿主机启动；全程 Win32 API（ReadDirectoryChangesW、NTFS USN 日志、Restart Manager、事件日志、IP Helper、Shell）—— 不会每个文件起一次 PowerShell，也不需要 Python/Node 运行时。
- **单文件，37 个类型化工具**：14 个只读文件/搜索工具 + 22 个主机侧工具（`run`、`write`、注册表、服务、TCP 端口表、事件日志、窗口、剪贴板、截图、计划任务、后台任务、重启应用）+ `update`（带 SHA-256 与可选 Sigstore 校验的自更新）。
- **为 Agent 设计**：TAB/JSON/JSONL/TSV 输出、稳定退出码、`batch`、可取消调用、2 MiB 结果上限、`--budget`/`--state` 断点续扫，以及 PID 复用安全的 job/restart 处理。

## 方案对比

| | 内置 filesystem MCP | Shell / PowerShell 包装 | **ffr-mcp** |
|---|---|---|---|
| 文件访问 | 读写 + 文件名搜索 | 通过 shell 命令 | 14 个类型化工具：有界 `read`、原子 `write`、字节级补丁、移动/复制/删除 |
| 内容搜索与快照 | 没有内容 grep 或 SQLite 索引 | 取决于 shell 命令 | 流式 `grep`、`find`、单遍 `report`、SQLite `index`/`diff`/`query` |
| Windows 主机操作 | 无 | 命令/脚本，输出非结构化 | 类型化注册表、服务、事件日志、TCP 端口、文件占用、窗口、剪贴板、截图、后台任务、重启 |
| 运行时 | Node.js | PowerShell / Python / Node | 单个 ~4 MB Rust exe，零运行时 |
| 启动 | 运行时 + 脚本启动 | 每次调用都要起 shell | ~10 ms |
| 接口 | 仅 MCP | 不统一 | MCP 服务器 + CLI + 单次 `call` |

## 环境要求

- **Windows 10/11 x64**（主要目标）。CLI 文件/搜索工具也能在 Unix 编译；主机侧工具仅 Windows，其他平台返回 "Windows only"。
- **构建**：Rust stable（在 1.98 上测试）+ MSVC 链接器（VS 2022 Build Tools），目标 `x86_64-pc-windows-msvc`。
- **测试**：Python 3.11+（用到 `tomllib`；缺失时给出明确报错）。

## 构建

```powershell
cargo build --locked --release --target x86_64-pc-windows-msvc
# -> target\x86_64-pc-windows-msvc\release\ffr.exe
```

`--locked` 按 `Cargo.lock` 锁定依赖版本构建。发布二进制仍未做 Authenticode 签名（没有代码签名证书），Windows SmartScreen 仍可能提示；每个 Release 都提供 SHA-256 校验和、无密钥 Sigstore 签名包与 GitHub 构建来源证明（见下文 **自更新与 Sigstore 校验**），`ffr update` 会自动校验它们。

`.cargo/config.toml` 给 8 个只有主机侧工具才用到的 DLL 加了 MSVC `/DELAYLOAD` 链接参数（`SHELL32`、`wevtapi`、`ADVAPI32`、`IPHLPAPI`、`USER32`、`RstrtMgr`、`GDI32`、`bcryptprimitives` + `delayimp.lib`）：首次调用才加载，进程启动从 ~17 ms 降到 ~10 ms，行为不变。不需要可删掉该文件。

## 一键部署（Windows）

在仓库目录下（PowerShell）：

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

脚本会：

1. 需要时用 `cargo build --locked --release` 构建 `ffr.exe`，或复用已有二进制/已安装副本（两者都会运行 `--version` 校验：退出码 0 且输出 `ff <版本>`），
2. 安装到 `%LOCALAPPDATA%\Programs\ffr\ffr.exe`（复制后校验 SHA-256）并把该目录加进用户 PATH，
3. 把 `ff` MCP 服务器注册进 Claude Desktop 的 `claude_desktop_config.json`、Codex 的 `~/.codex/config.toml`（由 `install_helper.py` 按 TOML 顶层表扫描并就地替换，随后用 `tomllib` 重新解析校验）以及 CC Switch 的 `mcp_servers` 表（`enabled_codex = 1`）。没安装的 harness（没有 Claude Desktop 配置目录、没有 `~/.codex`、没有 `~/.cc-switch/cc-switch.db`）会打印 `... not found - skipped` 提示后跳过，安装器仍以退出码 0 结束；目标存在但更新失败（缺 `enabled_codex` 列、写入或回读校验失败）仍一律报错；显式传入的 `-ClaudeConfig` / `-CodexConfig` / `-CcSwitchDb` 路径必须已存在。传 `-RequireClaude` / `-RequireCodex` / `-RequireCcSwitch`（或 `-Strict` 一次全开）可把"缺失"恢复为报错，传 `-PromptMissing` 则改为询问 `Skip? [Y/n]`（默认 Y）。已有文件先备份为 `*.bak-<时间戳>`（重名时加唯一后缀）；已有的 `[mcp_servers.ff]` 表就地更新（保留额外键、子表和注释）；其它 MCP 服务器和 CC Switch 行不动。

Python 3.11+（含 `sqlite3` 与 `tomllib`）只在确实需要编辑 Codex 配置或 CC Switch 数据库时才要求 —— 两者都不存在或被跳过时，安装器根本不会去找 Python。目标存在但缺少 Python 时会报错，并提示安装 Python 3.11+ 或传 `-SkipCodex` / `-SkipCcSwitch`。

完成后重启 Claude Desktop / Codex / CC Switch 即可加载。

参数：`-Exe <路径>`（用指定二进制）、`-NoBuild`、`-SkipClaude`、`-SkipCodex`、`-SkipCcSwitch`、`-SkipPath`、`-InstallDir <目录>`、`-ClaudeConfig <文件>`、`-CodexConfig <文件>`、`-CcSwitchDb <文件>`、`-RequireClaude`、`-RequireCodex`、`-RequireCcSwitch`、`-Strict`、`-PromptMissing`。

### 部署提示词（直接发给你的 AI）

如果你的 Agent 能执行 shell 命令，把这段发给它：

```text
请在本机（Windows）部署 ffr MCP 服务器：
1. 如果已有 ffr 仓库就进入该目录；没有就问我本地路径（或自行 clone）。
2. 如未构建：cargo build --locked --release --target x86_64-pc-windows-msvc
   （若找不到 cargo，安装 Rust（https://rustup.rs）和 VS Build Tools）。
3. 运行：powershell -ExecutionPolicy Bypass -File .\install.ps1
   它会装到 %LOCALAPPDATA%\Programs\ffr\ffr.exe、加入 PATH，并把 "ff" 服务器合并进
   Claude Desktop 的 claude_desktop_config.json、~\.codex\config.toml 以及 CC Switch 的
   mcp_servers 表（已有配置先备份；已有的 [mcp_servers.ff] 块会更新为新路径；不要删除或改动其它 MCP 服务器）。
   没安装的 harness 会打印提示后跳过（退出码 0）；要三个都强制存在就加 -Strict。
4. 验证安装输出显示 "ff 3.4.0-rust"（& "$env:LOCALAPPDATA\Programs\ffr\ffr.exe" --version），
   并且配置里出现 mcpServers.ff / [mcp_servers.ff]，command 指向 …\ffr.exe、args 为 ["mcp"]
   （CC Switch 中 ff 也已对 Codex 启用）。
5. 完成后提醒我完全退出并重启 Claude Desktop / Codex / CC Switch，然后确认 ff MCP 已连接且有 37 个工具
   （随便 ls 一个目录即可验证）。
```

## 作为 MCP 服务器使用

`ffr.exe mcp` 通过 stdio 说 MCP（换行分隔的 JSON-RPC 2.0）。`initialize` 在支持的协议版本中协商（`2026-07-28`、`2025-11-25`、`2025-06-18`、`2025-03-26`、`2024-11-05`；其它一律回 `2025-03-26`）。工具经 `tools/list` / `tools/call` 提供。stdin 每行上限 1 MiB（超长行返回 `-32600` 错误且服务器继续运行）；单次工具结果文本上限 2 MiB（超限截断并附明确截断标记）；`batch` 最多 32 个调用并共享同一 2 MiB 预算。`tools/call` 在工作线程执行（最多 8 个并发），所以 `ping` / `tools/list` 始终可响应；`notifications/cancelled` 会中止正在运行的 `watch`、`run` 或 `fetch`（fetch 在 stdout 与 `out=FILE` 两种模式下都会终止 curl）并抑制其响应。stdin EOF 时服务器会取消全部在途调用，最多等待 1 秒清理后退出（Job Object 配置 `KILL_ON_JOB_CLOSE`，子进程树随进程退出而被杀掉）。`batch` 的截断发生在各条目的 `text` 字段内，并附显式 `truncated` 布尔值（条目级与顶层）；尾部预留按剩余条目实际序列化长度计算，工具名中的控制字符替换为 `.` 并裁剪长度，因此批量响应始终是 2 MiB 内的合法 JSON。服务器启动时还会拉起一个独立的更新检查线程：先等待 4 秒，最多每 24 小时检查一次 Release 清单，缓存结果，并在发现新版本时向 stderr 输出一条提示；它绝不会阻塞初始化或工具调用（用 `FFR_NO_UPDATE_CHECK=1` 关闭）。

Claude Desktop（`claude_desktop_config.json`）：

```json
{
  "mcpServers": {
    "ff": { "command": "C:\\path\\to\\ffr.exe", "args": ["mcp"] }
  }
}
```

Codex / 其他 TOML 客户端：

```toml
[mcp_servers.ff]
command = "ffr.exe"
args = ["mcp"]
```

## 自更新与 Sigstore 校验

每个 Release 都会发布 `latest.json` 清单、无密钥 Sigstore 签名包（`ffr.exe.sigstore.json`、`ffr-mcp-<tag>-win64.zip.sigstore.json`）和 GitHub 构建来源证明。更新器内置于 `ffr.exe`（无独立更新服务、不引入额外依赖），且完全不进入 CLI 启动和工具热路径：

```powershell
ffr update --check      # 拉取 latest.json，显示当前/最新版本、大小、SHA-256、URL（不改动任何文件）
ffr update              # 下载、校验大小 + SHA-256（有 cosign 时再验 Sigstore），替换 exe
ffr update --sigstore   # 同上，但强制要求 cosign Sigstore 校验（缺少 cosign 或校验失败即中止）
ffr update --status     # 查看缓存的更新状态和上次更新结果
ffr update --auto on    # 开启自动更新（默认关闭）；--auto off 关闭
ffr update --force      # 版本相同时强制重装
```

- **安全替换**：清单里的 exe 只接受纯文件名（basename），大小有界（≤64 MiB），在触碰现有二进制前校验大小 + SHA-256；旧二进制保留为 `ffr.exe.bak-<old-sha8>`，新文件先暂存到 exe 同目录再改名就位（失败自动回滚）。状态文件在 `%LOCALAPPDATA%\ffr\update.json`（可用 `FFR_UPDATE_STATE` 覆盖），带锁防止并发更新。Windows 下用 `%SystemRoot%\System32\curl.exe` 下载，自动读取 Windows 系统代理（或 `HTTPS_PROXY`/`ALL_PROXY` 环境变量），并带 `--ssl-no-revoke` 兼容受限网络（仍校验证书链）。
- **Sigstore**：找到 `cosign`（`FFR_COSIGN` 或 `PATH`）时，`update` 会用本仓库 Release workflow 的身份（`https://github.com/taichiia/ffr-mcp/.github/workflows/release.yml@refs/tags/v*`）和 OIDC 签发者 `https://token.actions.githubusercontent.com` 验证下载 exe 的 `.sigstore.json` 签名包；`--sigstore` 把校验设为强制。没有 cosign 时仍会校验 SHA-256，结果记为 `skipped`。
- **MCP `update` 工具**：`action` = `check` | `apply`（默认）| `status` | `auto`，另有 `sigstore`、`force`、`timeout`、`json`。后台线程的自动更新默认关闭（`ffr update --auto on` 或 `FFR_AUTO_UPDATE=1` 开启）；`FFR_NO_UPDATE_CHECK=1` 可关闭后台检查。`FFR_UPDATE_BASE_URL` 可指向镜像（必须是 `https://`，测试可用 `http://localhost`/`127.0.0.1`/`[::1]`）。更新会替换磁盘上的 exe，重启 MCP 客户端后生效。

手动校验下载的 Release：

```powershell
cosign verify-blob --bundle ffr.exe.sigstore.json `
  --certificate-identity-regexp '^https://github\.com/taichiia/ffr-mcp/\.github/workflows/release\.yml@refs/tags/v[0-9]' `
  --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' ffr.exe
(Get-FileHash .\ffr.exe -Algorithm SHA256).Hash.ToLower() -eq ((Get-Content .\ffr.exe.sha256) -split '\s+')[0]
gh attestation verify ffr.exe --repo taichiia/ffr-mcp
```

Release 二进制仍然没有 Authenticode 签名（没有代码签名证书），首次下载时 SmartScreen 仍可能提示；SHA-256 + Sigstore 把每个产物绑定到本仓库的 Release workflow。

## 命令行速查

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

输出约定：默认裸 TAB 分隔行（无表头）；适用处支持 `--json`、`--jsonl`、`--tsv`（+ `--fields a,b,c`）。退出码：`0` 成功、`1` 出错、`3` 无匹配（find / grep / recent）。长扫描支持 `--budget 秒数 --state 文件` 暂停并续扫。

## 性能亮点

![ffr 3.3.1 对比 Windows 原生工具 — 加速比图（42 个成对基准，对数刻度）](docs/benchmark.zh-CN.png)

v3.3.1 基准的代表性结果（上图 42 个场景；中位墙钟时间，Windows 11 x64，AMD Ryzen 9 8940HX 16C/32T；基线为同机同轮实测的 Windows 内置工具；数字因机器/负载而异；提速 = 基线 ÷ ffr）：

| 任务 | ffr | 基线 | 提速 |
|---|---:|---:|---:|
| `sysinfo`（系统概况） | 17.9 ms | systeminfo.exe 3232.1 ms | **181×** |
| `read --tail` 大文件尾部 | 11.3 ms | PowerShell Get-Content -Tail 368.7 ms | **32.5×** |
| `report`（1.7k 文件树，单遍） | 15.3 ms | PowerShell Get-ChildItem 378.7 ms | **24.8×** |
| `big` Top-10（1.7k 文件树） | 16.0 ms | PowerShell Get-ChildItem 378.8 ms | **23.7×** |
| `recent` Top-10（1.7k 文件树） | 15.3 ms | PowerShell Get-ChildItem 382.6 ms | **25.0×** |
| `read --head` 大文件头部 | 10.8 ms | PowerShell Get-Content -TotalCount 246.8 ms | **22.9×** |
| `svc --filter`（服务过滤） | 14.1 ms | PowerShell Get-Service 241.7 ms | **17.1×** |
| `grep` 22 MB 正则忽略大小写 | 21.2 ms | findstr 210.0 ms | **9.9×** |
| `eventlog --messages`（10 条事件） | 29.2 ms | PowerShell Get-WinEvent 267.3 ms | **9.2×** |
| `grep` 22 MB 字面量 | 19.5 ms | findstr 40.1 ms | **2.06×** |
| `ls` 1,500 文件 | 10.6 ms | cmd dir /b 23.9 ms | **2.25×** |
| `du`（递归目录统计） | 12.9 ms | robocopy 27.9 ms | **2.16×** |
| `net --listen`（TCP 端口枚举） | 11.9 ms | netstat 20.5 ms | **1.72×** |
| `find`（递归查找） | 14.3 ms | cmd dir /s 24.5 ms | **1.71×** |
| `grep` 30 个日志文件 | 10.5 ms | findstr 15.6 ms | **1.49×** |

进程启动约 10 ms（`--version`）—— 比无参数 `findstr`（本轮 15.4 ms）和 `cmd /c exit`（17.5 ms）都快。同一个图里还有 15k 文件 / 600 目录的规模树：`grep` 比 `findstr` 快 3.9–5.8×、`du` 比 `robocopy` 快 3.9×、`find` 比 `cmd dir /s` 快 4.9×、`report`/`big`/`recent` 比 PowerShell 快 26–34×。唯一慢于原生基线的是 `svc --full`（0.92×），因为它还会返回 `sc query state= all` 不提供的每服务 start/path/account 字段。以上基准测于 v3.3.1；v3.4.0 新增的自更新完全位于热路径之外（只在执行 `ffr update*` 或 MCP 服务器启动后的后台线程中运行），启动与工具耗时不变。

## 工具一览（37 个）

### 文件与搜索 —— 只读（14）

| 工具 | 说明 |
|---|---|
| `ls` | 列目录（名字+类型；`long` 加大小/时间；`sort name\|size\|time`、`reverse`、`limit`）。默认不 stat。 |
| `stat` | 一个或多个路径的大小/时间/存在性。 |
| `du` | 递归目录大小（字节数+文件数）；`depth`、`top`、`db`（用索引）、`budget`/`state`。 |
| `report` | 一次遍历的目录体检：总量、Top 目录、最大文件、最近文件、年龄直方图。 |
| `big` | 树上最大的文件（可加 `hours` 只看近期）。 |
| `recent` | 最近 N 小时 / 某日期以来修改的文件。 |
| `find` | 按名字 glob / 大小 / 年龄找文件或目录；`detail` 返回 stat 行。 |
| `grep` | 文件内容正则/字面量搜索 → `path:line:text`。`ignore_case`、`files_only`、`max`、`binary`（字节偏移+可读片段）、`max_file_size_mb`（默认 64；必须为 0=不限或不超过 256 MiB 的有限值，非有限/超 256 直接报错；>32 MB 文本按行流式，>32 MB 二进制+正则在有限上限内整文件扫描；二进制+正则不支持不限模式；读取有上限并复核实际字节数；不使用 mmap；单行 >4 MiB 截断并加标记、计入统计；拒绝设备/管道路径；串行路径结果直接流式输出，并行池只在内存中保留有界有序批次（16 MiB）；去重集合有上限）。 |
| `read` | 按行读文件：`head` / `tail`（大文件在有界窗口内反向扫描）/ `start`+`lines` / `all`；`number` 加行号。单行 >4 MiB 截断并加标记；拒绝负数选择器和设备/管道路径。 |
| `index` | 一次扫描写入 SQLite 快照（`db`）；`exclude` 按目录名 glob 剪枝（可重复）。拒绝覆盖已存在的非索引文件；在唯一临时库中构建（失败/取消时清理）后原子替换。 |
| `diff` | 对比两个索引快照：新增/删除/变大/变小。 |
| `query` | 对索引执行只读 SQL。表：`entries(path, kind, size, mtime)`、`meta(k, v)`。`timeout` 秒（默认 30，1..86400，经 SQLite progress handler 可取消）；单元格 >1 MiB、输出约 >64 MiB、limit >100000 会截断并标记；无 `-wal` 的 WAL 索引以 `immutable=1` 打开，不生成附属文件。 |
| `watch` | Windows：`ReadDirectoryChangesW` 监听 N 秒，列出变大的文件。 |
| `usn` | Windows（管理员）：读 NTFS USN 变更日志并还原完整路径。有界（10 万条记录 / 50 万 MFT 路径 / 30 秒）；EOF 视为正常结束；`--since` 先解析再打开卷。 |

### 主机侧操作（22）

| 工具 | 说明 |
|---|---|
| `run` | 在主机运行进程并回传 stdout/stderr/退出码。`shell` none\|sh\|bash\|cmd\|ps\|pwsh、`cwd`、`timeout`（Windows 下杀整棵进程树）、`stdin`（字符串）/ `stdin_file`、`env`（`KEY=VALUE`）、`max_bytes` 每流、`elevate`（UAC）、`json`。 |
| `write` | 写/追加/打补丁。内容：`text` 或 `stdin_file`；`append`、`mkdirs`。补丁：`old` + `new`（+ `all`），**字节级**（二进制安全），必须提供 `new`（`new=""` 删除匹配文本）并拒绝空 `old`；非追加写入经临时文件原子替换。`dry_run`。 |
| `cp` | 复制文件/目录：`paths=[SRC..., DST]`、`recursive`、`dry_run`。拒绝把目录复制进自身。 |
| `mv` | 移动/改名：`paths=[SRC..., DST]`。目标已存在默认拒绝（`force=true` 才覆盖）；仅真实跨卷错误才回退 copy+delete。`dry_run`。 |
| `rm` | 删除文件/目录：`recursive`、`trash`（进回收站，仅固定卷且回收站可用时成功，否则报错）、`dry_run`。 |
| `mkdir` | 建目录：`parents`、`dry_run`。 |
| `touch` | 创建空文件或更新修改时间。 |
| `reg` | 读注册表：如 `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run`；`value`、`max`。 |
| `eventlog` | 读 Windows 事件日志：`log`、`max`（1..10000；默认 50）、`level`、`event_id`、`since`、`messages`；可取消。 |
| `svc` | 列出服务（name/state/pid/display；`filter`、`state`、`running`、`json`）或启动项（`startup`）。`full`：追加 start/path/account（每服务多一次配置查询）。 |
| `net` | 带归属进程的 TCP 监听+连接（IPv4 与 IPv6；`listen`、`pid`）。 |
| `sysinfo` | 主机概况：主机名、CPU、内存、磁盘、屏幕尺寸、uptime、pid、是否提权。 |
| `handles` | 哪个进程占用着文件/目录（Restart Manager）。 |
| `windows` | 顶层窗口：hwnd、pid、进程、标题、类名、可见性、矩形；`all`、`filter`。 |
| `clip` | 读剪贴板文本，或设置（`set`、`set_file`）。 |
| `screen` | 截全屏存 PNG（`out`，默认 `%TEMP%\ff-screen-<ns>.png`，唯一纳秒时间戳）。 |
| `schedule` | 名字为 `ff-<name>` 的 Windows 计划任务：`list` / `add`（`at`、`cmd`、`daily`、`date`）/ `del`。 |
| `open` | 用默认程序打开文件、目录或 URL（ShellExecute）。 |
| `fetch` | 经主机 curl 发 HTTP(S) 请求（`out`、`timeout`、`header`）。仅 `http://`/`https://`，协议受限，最多 10 次重定向；curl 带 `-q`，忽略 `~/.curlrc` / `_curlrc`。 |
| `job` | 后台任务：`start`（`cmd`、`name`、`cwd`、`shell`）、`list`、`logs`（流式；`tail`、`err`）、`stop`（核验每个 PID 的进程创建时间以防复用，并杀掉经核验的后代进程树）、`clean`。日志在 `%TEMP%\ffjobs`。 |
| `batch` | 一次往返执行多个工具调用：`calls=[{tool, args}, ...]` → `{"results": [{tool, ok, code, text}, ...]}`。 |
| `restart` | 按名字（如 `notepad`、`claude`、`codex`）或 `pid` 杀掉全部匹配进程（有系统关键进程护栏，含 PID 4 / `IsProcessCritical`），`wait` 秒（默认 2）后按原始命令行重新拉起主实例；MSIX/Store 打包应用走 `explorer.exe shell:AppsFolder\<AUMID>` 激活。重新拉起使用经核验的绝对 exe 路径（`lpApplicationName`，不按当前目录搜索）。`relaunch=false` 只杀；`dry_run` 预演。 |

### 自更新（1）

| 工具 | 说明 |
|---|---|
| `update` | 从最新 GitHub Release 自更新。MCP：`action` = `check` / `apply`（默认）/ `status` / `auto`，另有 `sigstore`、`force`、`timeout`、`json`。CLI：`--check`、`--status`、`--auto on\|off`、`--force`、`--sigstore`（强制 cosign 校验）、`--base`（镜像；https 或测试用 localhost http）、`--timeout`、`--json`。经系统 curl 下载，校验大小 + SHA-256（有 cosign 时再验 Sigstore），旧 exe 备份为 `ffr.exe.bak-<sha8>`，状态存于 `%LOCALAPPDATA%\ffr\update.json`。详见 **自更新与 Sigstore 校验**。 |

## 安全与行为说明

- 主机侧工具以**你的用户权限执行、无确认提示** —— 和你在终端里跑的脚本一样。对 `rm`、`mv`、`write` 请自觉谨慎。
- `rm` 默认永久删除（`trash=true` 进回收站）；`mv` 不静默覆盖（需 `force`）。
- `watch --seconds`、`--budget`、`restart --wait` 有范围校验（有限值 0..86400 / 0..3600）。
- `write` 补丁模式必须提供 `new`（`new=""` 删除匹配文本）并拒绝空 `old`；除 `append` 外的写入先写临时文件再原子替换。`rm --trash` 对非固定卷或回收站不可用的情况直接报错。
- `--state` 文件带魔数（`ff-state-v1`）并原子写入；`du`/`big`/`recent`/`find`/`report` 拒绝显式指向目录或已存在非 state 文件的路径。`find --limit` 有界（0..100000）。`read`、`ls`、`grep` 拒绝设备/管道路径（`\\.\...`、`//./...`、DOS 保留名）。
- `read` 与 `grep` 单行上限 4 MiB（加标记/计入统计），拒绝负数选择器；大文件 `read --tail` 在有界窗口内反向扫描而不整文件加载，`grep` 直接流式输出结果行不堆积。
- `query` 带超时（`--timeout`，默认 30 秒，1..86400），经 SQLite progress handler 可取消；单元格 ≤1 MiB、总输出约 64 MiB、`limit` ≤100000，截断会报告（JSON 的 `truncated` + stderr 提示）。没有 `-wal` 的只读 WAL 库以 `immutable=1` 打开，不生成 `-wal`/`-shm` 附属文件。
- `index` 拒绝覆盖已存在的非索引文件，在唯一临时库中构建（失败/取消时清理）；带 `db` 的读取与 `query`/`diff`/`job logs`/`usn`/`eventlog` 都响应取消。`run --max-bytes` 为 1..64 MiB（拒绝 0）；`--elevate` 把 argv/env/cwd 直接传给 `ffr __elevrun` helper（不经 cmd.exe 二次解析）。`job stop` 杀掉经创建时间核验的后代进程树。
- `restart` 用同一句柄读取映像名与创建时间，校验关键进程（含 PID 4），重新拉起时直接使用经核验的绝对 exe 路径。`fetch` 带 `-q`（忽略 `~/.curlrc`）；`usn` 有界（10 万条 / 50 万路径 / 30 秒，EOF 为成功）；`eventlog max` 为 1..10000；`screen` 默认文件名使用唯一纳秒时间戳；发布二进制未做 Authenticode 签名（请核对 CI SHA-256、Sigstore 签名包或自行构建）。
- `update` 只从 `https://` 基址下载（测试可用 `http://localhost`/`127.0.0.1`/`[::1]`），替换二进制前校验清单中的 exe 文件名（纯 basename）、大小（1..64 MiB）与 SHA-256，保留 `ffr.exe.bak-<sha8>`；未显式开启（`--auto on` / `FFR_AUTO_UPDATE=1`）时绝不自动应用。后台检查最多每 24 小时一次，可用 `FFR_NO_UPDATE_CHECK=1` 关闭。清单/二进制通过宿主 `curl.exe` 下载；Sigstore 校验依赖外部 `cosign`（`--sigstore` 在缺失时直接失败）。
- **MCP 模式下 `write stdin=true` 与 `run stdin="-"` 会被拒绝** —— 主机 stdin 就是 JSON-RPC 通道。（CLI 下两者可用。）
- 对承载当前 MCP 会话的应用执行 `restart`（例如 `claude`）会断开该会话的连接；重启已先排程，所以 `wait` 秒后应用会自己回来。
- `run --elevate` 会触发 UAC 弹窗；不带它时一切按调用者的完整性级别运行。
- MCP stdio 限制：请求行 ≤ 1 MiB、结果文本 ≤ 2 MiB（附截断标记）、`batch` ≤ 32 个调用（共享 2 MiB 预算）、`tools/call` 并发 ≤ 8；`notifications/cancelled` 可中止运行中的 `watch`/`run`。
- `grep` 不使用 mmap（流式/直接读取），日志被其它进程轮转或截断时不会触发 `EXCEPTION_IN_PAGE_ERROR` 拖垮服务器。
- `run` 与 `fetch`（stdout 与 `out=FILE` 两种模式）的子进程都放进配置了 `KILL_ON_JOB_CLOSE` 的 Job Object；fetch 的 curl 在取消时被终止（Job 分配失败时回退为直接按 PID 终止）；关闭 MCP stdin 会取消在途工具并最多等待 1 秒，随后直接退出（Job 句柄关闭即杀掉子进程树），卡住的工具不会无限阻塞关停，也不会留下孤儿子进程。
- `install.ps1` 会校验每个复用的/安装的二进制（`--version` 退出码 0 且输出 `ff <版本>`），复制后比对 SHA-256；备份名加唯一后缀；PATH 插入做大小写/引号规范化并限制长度；校验 Claude JSON 结构与 Python 探测（3.11+、`tomllib`、`sqlite3`、`py -3` 候选）。不对 TOML 做正则替换：`install_helper.py` 跳过字符串/注释识别真正的顶层表，只就地更新 `[mcp_servers.ff]` 表（保留额外键、子表和注释），重解析并比对其它配置未变后原子写入。没安装的 harness（无 Claude Desktop 目录、无 `~/.codex`、无 CC Switch 数据库）默认跳过并打印提示、退出码 0，且不需要 Python；显式 `-ClaudeConfig`/`-CodexConfig`/`-CcSwitchDb` 路径必须存在；目标存在但无法更新（缺 `enabled_codex` 列、需要编辑却缺 Python 3.11+、回读校验失败）仍是错误；`-RequireClaude`/`-RequireCodex`/`-RequireCcSwitch`/`-Strict` 恢复为缺失即报错，`-PromptMissing` 则询问 `Skip? [Y/n]`（默认 Y）。

## 测试

```powershell
python tests/test_ffr.py target\x86_64-pc-windows-msvc\release\ffr.exe
```

146 项检查：MCP 协议协商 / 工具 schema / stdin 防护，MCP 加固（超长请求行、结果/批量字节上限、大批量截断后仍是合法 JSON 且带 `truncated` 标志、转义工具名的批量预算、异步 `watch`、`watch`/`run`/`fetch` 的 `notifications/cancelled` 取消、stdin EOF 清理且不遗留 `run` 子进程或挂起的 `fetch`（stdout 与 `out=FILE` 两种模式）、流式 `fetch`），文件系统安全回归（字节级补丁、mv 覆盖防护、cp 自包含、job PID 复用防护、流式日志），cwd 劫持，grep 边界/空模式、>32 MB 二进制跨块、不限模式与超大/非有限上限拒绝回归，query 只读（ATTACH / VACUUM INTO）、run 进程树超时、restart 创建时间校验、时间格式化与 `--since` 解析、install.ps1 的 TOML 安全收敛、CC Switch 写入、缺失 harness 默认跳过（无需 Python）、`-Require*` / `-Strict` / `-PromptMissing` 与显式路径校验，以及 FFI 冒烟（sysinfo、svc、net、eventlog、handles、reg）。第 7 轮回归还覆盖 state 文件拒绝/魔数 + 暂停续扫、write 缺 `--new` 与原子替换、超长行/tail 边界和负数选择器、设备路径拒绝、`run` max_bytes=0 与提权 helper 直传 argv/env/cwd、eventlog max 边界、index 拒绝非索引、WAL 附属文件规避、query 超时/取值上限/limit 截断、fetch `-q` 忽略 `.curlrc`、MCP 取消失控 query 与 `run` 子进程树、job 后代树终止、restart 关键进程拒绝、grep >32 MB 二进制字面量 `-i`、glob 字符类，以及安装器保留 Codex 额外键与拒绝无效 exe。性能优化回归还覆盖 `grep -i` 字面量跨块边界与大小写混合、多文件并行池（`--files-only`、`--max`、无匹配）、`find --limit` 截断、`du` 并行目录汇总，以及 `svc` 默认与 `--full`（CLI 与 MCP）。自更新回归覆盖 `update --status`/`--auto on|off`、清单 check、apply（备份+替换）、已是最新时的无操作与 `--force`、SHA-256 不匹配中止、`--sigstore` 门槛（缺少签名包 / 缺少 cosign）、MCP `update` 工具以及后台检查线程。需要 Windows 桌面会话，不需要管理员。

## 关键词 / Topics

`mcp` · `mcp-server` · `model-context-protocol` · `claude` · `claude-desktop` · `claude-code` · `codex` · `windows` · `rust` · `file-search` · `grep` · `filesystem` · `desktop-automation` · `ai-agents` · `tool-use` · `cli`

## 许可

[MIT](LICENSE)
