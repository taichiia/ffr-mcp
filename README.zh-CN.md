# ffr-mcp — 给你的 AI 一个 Windows 主机工具箱

[English](README.md) | **简体中文**

[![CI](https://github.com/taichiia/ffr-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/taichiia/ffr-mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/taichiia/ffr-mcp?style=flat-square)](https://github.com/taichiia/ffr-mcp/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)
![Windows x64](https://img.shields.io/badge/platform-Windows%20x64-0078D4?style=flat-square)

**快速文件搜索 + 37 个原生 Windows 主机工具，通过 MCP 暴露 —— 直接在宿主机（Agent 沙箱之外）运行，单个 ~4 MB Rust exe，~10 ms 启动，零运行时依赖。**

**性能速览：** ~10 ms 冷启动、无逐次 shell 启动开销、流式 `grep`、单遍 `report`、SQLite 快照 —— 42 项基准中 41 项快于 Windows 原生工具，最高快 163×（`systeminfo`），较 PowerShell 基线快 9–37×。

![ffr 对比 Windows 原生工具 — 精选加速比：42 项中 41 项快于原生，最高 163×（systeminfo）](docs/benchmark-hero.zh-CN.png)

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

## 为什么选 ffr

- **快字优先**：原生 Rust/Win32，~10 ms 冷启动 —— 无解释器、不会每次调用起一次 PowerShell/cmd。流式 `grep`（不用 mmap、有界批次）、单遍 `report`、反向窗口 `read --tail`、SQLite `index`/`query`/`diff` 快照，以及超大目录的 `--budget`/`--state` 暂停续扫。
- **真实主机直连（沙箱之外）**：由 MCP 客户端以你的用户令牌（非 SYSTEM）作为宿主机进程启动；全程 Win32 API（ReadDirectoryChangesW、NTFS USN 日志、Restart Manager、事件日志、IP Helper、Shell）。沙箱通常禁止的操作 —— 截图、注册表、服务、事件日志、查看文件占用、重启应用 —— 都是普通的类型化工具调用。
- **单文件，37 个类型化工具**：14 个只读文件/搜索工具 + 22 个主机侧工具（`run`、`write`、注册表、服务、TCP 端口、事件日志、窗口、剪贴板、截图、计划任务、后台任务、重启应用）+ `update`（带 SHA-256 与可选 Sigstore 校验的自更新）。不需要 Python/Node 运行时。
- **为 Agent 设计**：TAB/JSON/JSONL/TSV 输出（`--fields` 可裁剪 token），稳定退出码，`batch`（一次 MCP 往返最多 32 个调用），可取消调用，2 MiB 结果上限并带明确截断标记，PID 复用安全的 job/restart 处理。

| | 内置 filesystem MCP | Shell / PowerShell 包装 | **ffr-mcp** |
|---|---|---|---|
| 文件访问 | 读写 + 文件名搜索 | 通过 shell 命令 | 14 个类型化工具：有界 `read`、原子 `write`、字节级补丁、移动/复制/删除 |
| 内容搜索与快照 | 没有内容 grep 或 SQLite 索引 | 取决于 shell 命令 | 流式 `grep`、`find`、单遍 `report`、SQLite `index`/`diff`/`query` |
| Windows 主机操作 | 无 | 命令/脚本，输出非结构化 | 类型化注册表、服务、事件日志、TCP 端口、文件占用、窗口、剪贴板、截图、后台任务、重启 |
| 运行时 | Node.js | PowerShell / Python / Node | 单个 ~4 MB Rust exe，零运行时 |
| 启动 | 运行时 + 脚本启动 | 每次调用都要起 shell | ~10 ms |
| 接口 | 仅 MCP | 不统一 | MCP 服务器 + CLI + 单次 `call` |

## 性能

![ffr 对比 Windows 原生工具 — 加速比图（42 个成对基准，对数刻度）](docs/benchmark.zh-CN.png)

ffr 1.0.3 的代表性基准结果（42 个场景；中位墙钟时间，Windows 11 x64，AMD Ryzen 9 8940HX 16C/32T；基线为同机同轮实测的 Windows 内置工具；数字因机器/负载而异；提速 = 基线 ÷ ffr）：

| 任务 | ffr | 基线 | 提速 |
|---|---:|---:|---:|
| `sysinfo`（系统概况） | 21.4 ms | systeminfo.exe 3489.0 ms | **163×** |
| `read --tail` 大文件尾部 | 11.6 ms | PowerShell Get-Content -Tail 404.9 ms | **34.8×** |
| `report`（1.7k 文件树，单遍） | 18.1 ms | PowerShell Get-ChildItem 387.2 ms | **21.4×** |
| `svc --filter`（服务过滤） | 17.8 ms | PowerShell Get-Service 306.8 ms | **17.3×** |
| `eventlog --messages`（10 条事件） | 30.8 ms | PowerShell Get-WinEvent 374.8 ms | **12.2×** |
| `grep` 22 MB 正则忽略大小写 | 24.1 ms | findstr 206.3 ms | **8.58×** |
| `ls` 1,500 文件 | 10.9 ms | cmd dir /b 25.8 ms | **2.36×** |
| `grep` 22 MB 字面量 | 19.4 ms | findstr 40.8 ms | **2.10×** |
| `du`（递归目录统计） | 14.2 ms | robocopy 29.2 ms | **2.05×** |
| `net --listen`（TCP 端口枚举） | 15.0 ms | netstat 24.5 ms | **1.63×** |

进程启动约 10 ms（`--version`）—— 比无参数 `findstr`（本轮 14.2 ms）和 `cmd /c exit`（17.6 ms）都快。同一张图还覆盖 `read --head`、`big`、`recent`、`find` 以及 15k 文件 / 600 目录的规模树（如多文件 `grep` 比 `findstr` 快 4.0–7.5×、`du` 比 `robocopy` 快 5.3×、`find` 比 `cmd dir /s` 快 5.8×、`report`/`big`/`recent` 比 PowerShell 快 31–37×）。**41/42 项 ≥ 原生**；唯一慢于原生基线的是 `svc --full`（0.98×），因为它还会返回 `sc query state= all` 不提供的每服务 start/path/account 字段。基准测于 `main` `7ebaa59`（自报 `ff 1.0.3-rust`，含合并的 #4 index 快照修复）；自更新完全位于热路径之外。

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

## 主机访问与信任

`ffr.exe mcp` 由你的 MCP 客户端作为普通宿主机进程启动，不受 Agent 的文件/网络/进程沙箱限制 —— Agent 由此获得通往真实主机的**主机直连（host link）**：

- **使用你的权限，而非 SYSTEM**：工具以你的用户令牌与完整性级别运行，Windows ACL 仍然生效；只有 `run --elevate` 才触发 UAC（`usn` 需要管理员会话）。
- **无确认提示**：14 个文件/搜索工具只做只读检查与索引（`index` 只写入你指定路径的快照库）；22 个主机侧工具可在你的权限下改变机器（执行命令、写/改文件、结束/重启进程、管理计划任务），`update` 会用经过校验的 Release 替换 `ffr.exe` 本体 —— 和你自己运行脚本是同一级信任。启用 `ff` 应视作安装一个本地自动化工具。内置护栏：`dry_run`、回收站 `trash`、原子写入、PID + 创建时间核验、拒绝关键进程、资源上限、超时与取消。
- **与沙箱 Agent 并存**：Claude Desktop、Claude Code、Codex 等 MCP 客户端在本地启动该服务器；Agent 保留自己的沙箱工具，只在需要真实主机能力或原生 Windows 高速操作时调用 `ff`。

## 工具一览（37 个）

精确限制与边界行为见 [docs/SAFETY.md](docs/SAFETY.md)（英文）。

### 文件与搜索 —— 只读（14）

| 工具 | 说明 |
|---|---|
| `ls` | 列目录（名字+类型）；`long` 加大小/时间，`sort`、`reverse`、`limit`。默认不 stat。 |
| `stat` | 一个或多个路径的大小/时间/存在性。 |
| `du` | 递归目录大小（字节数+文件数）：`depth`、`top`、`db`、`budget`/`state`。 |
| `report` | 一次遍历的目录体检：总量、Top 目录、最大文件、最近文件、年龄直方图。 |
| `big` | 树上最大的文件（可加 `hours` 只看近期）。 |
| `recent` | 最近 N 小时 / 某日期以来修改的文件。 |
| `find` | 按名字 glob、大小或年龄找文件/目录；`detail` 返回 stat 行。 |
| `grep` | 文件内容正则/字面量搜索 → `path:line:text`：`ignore_case`、`files_only`、`max`、`binary`、`max_file_size_mb`（默认 64）。流式；不用 mmap。 |
| `read` | 按行读文件：`head` / `tail`（大文件有界反向扫描）/ `start`+`lines` / `all`；`number` 加行号。 |
| `index` | 一次扫描写入 SQLite 快照（`db`）；`exclude` 按目录名 glob 剪枝（可重复）。 |
| `diff` | 对比两个索引快照：新增/删除/变大/变小。 |
| `query` | 对索引执行只读 SQL。表 `entries(path, kind, size, mtime)`、`meta(k, v)`；`timeout`。 |
| `watch` | Windows：`ReadDirectoryChangesW` 监听 N 秒，列出变大的文件。 |
| `usn` | Windows（管理员）：读 NTFS USN 变更日志并还原完整路径。 |

### 主机侧操作（22）

| 工具 | 说明 |
|---|---|
| `run` | 在主机运行进程并回传 stdout/stderr/退出码：`shell` none\|sh\|bash\|cmd\|ps\|pwsh、`cwd`、`timeout`（杀整棵进程树）、`stdin` / `stdin_file`、`env`、`max_bytes`、`elevate`（UAC）、`json`。 |
| `write` | 写/追加/打补丁：`text` 或 `stdin_file`、`append`、`mkdirs`；补丁 `old` + `new`（+ `all`）为字节级；除 `append` 外原子写入；`dry_run`。 |
| `cp` | 复制文件/目录：`paths=[SRC..., DST]`、`recursive`、`dry_run`。 |
| `mv` | 移动/改名：`paths=[SRC..., DST]`；无 `force` 绝不覆盖；`dry_run`。 |
| `rm` | 删除文件/目录：`recursive`、`trash`（回收站）、`dry_run`。 |
| `mkdir` | 建目录：`parents`、`dry_run`。 |
| `touch` | 创建空文件或更新修改时间。 |
| `reg` | 读注册表：键、`value`、`max`。 |
| `eventlog` | 读 Windows 事件日志：`log`、`max`（1..10000，默认 50）、`level`、`event_id`、`since`、`messages`。 |
| `svc` | Windows 服务（`filter`、`state`、`running`、`json`）、启动项（`startup`），或 `full` 追加 start/path/account。 |
| `net` | 带归属进程的 TCP 监听+连接（IPv4 与 IPv6；`listen`、`pid`）。 |
| `sysinfo` | 主机概况：主机名、CPU、内存、磁盘、屏幕尺寸、uptime、pid、是否提权。 |
| `handles` | 哪个进程占用着文件/目录（Restart Manager）。 |
| `windows` | 顶层窗口：hwnd、pid、进程、标题、类名、可见性、矩形；`all`、`filter`。 |
| `clip` | 读剪贴板文本，或设置（`set`、`set_file`）。 |
| `screen` | 截全屏存 PNG（`out`，默认 `%TEMP%\ff-screen-<ns>.png`）。 |
| `schedule` | 名字为 `ff-<name>` 的 Windows 计划任务：`list` / `add`（`at`、`cmd`、`daily`、`date`）/ `del`。 |
| `open` | 用默认程序打开文件、目录或 URL（ShellExecute）。 |
| `fetch` | 经主机 curl 发 HTTP(S) 请求（`out`、`timeout`、`header`）；仅 http/https，忽略 `~/.curlrc`。 |
| `job` | 后台任务：`start`（`cmd`、`name`、`cwd`、`shell`）、`list`、`logs`（流式；`tail`、`err`）、`stop`（PID 复用安全地杀进程树）、`clean`。 |
| `batch` | 一次往返执行多个工具调用：`calls=[{tool, args}, ...]`。 |
| `restart` | 按 `name` 或 `pid` 杀掉进程，`wait` 秒后按原始命令行重新拉起主实例；`relaunch=false`、`dry_run`；系统关键进程拒绝。 |

### 自更新（1）

| 工具 | 说明 |
|---|---|
| `update` | 从最新 GitHub Release 自更新：MCP `action` = `check` / `apply`（默认）/ `status` / `auto`，另有 `sigstore`、`force`、`timeout`、`json`；CLI 参数见下文 **自更新与 Sigstore 校验**。 |

## 一键部署（Windows）

在仓库目录下（PowerShell）：

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

脚本会：

1. 需要时用 `cargo build --locked --release` 构建 `ffr.exe`，或复用已有二进制/已安装副本（两者都会运行 `--version` 校验：退出码 0 且输出 `ff <版本>`），
2. 安装到 `%LOCALAPPDATA%\Programs\ffr\ffr.exe`（复制后校验 SHA-256）并把该目录加进用户 PATH，
3. 把 `ff` MCP 服务器注册进 Claude Desktop 的 `claude_desktop_config.json`、Codex 的 `~/.codex/config.toml`（TOML 安全编辑，随后用 `tomllib` 重新解析校验）以及 CC Switch 的 `mcp_servers` 表（`enabled_codex = 1`）。没安装的 harness（没有 Claude Desktop 配置目录、没有 `~/.codex`、没有 `~/.cc-switch/cc-switch.db`）会打印提示后跳过，退出码 0；显式传入的 `-ClaudeConfig` / `-CodexConfig` / `-CcSwitchDb` 路径必须已存在，目标存在但无法更新仍一律报错。`-RequireClaude` / `-RequireCodex` / `-RequireCcSwitch`（或 `-Strict` 一次全开）把缺失恢复为报错；`-PromptMissing` 则询问 `Skip? [Y/n]`（默认 Y）。已有文件先备份为 `*.bak-<时间戳>`；已有的 `[mcp_servers.ff]` 表就地更新（保留额外键、子表和注释）；其它 MCP 服务器和 CC Switch 行不动。

Python 3.11+（含 `sqlite3` 与 `tomllib`）只在确实需要编辑 Codex 配置或 CC Switch 数据库时才要求 —— 两者都不存在或被跳过时，安装器根本不会去找 Python。目标存在但缺少 Python 时会报错，并提示安装 Python 3.11+ 或传 `-SkipCodex` / `-SkipCcSwitch`。

安装器还会探测 `cosign`（`FFR_COSIGN` 或 PATH），找不到时打印一条提示 —— 此时 `ffr update` 只校验 SHA-256 并记录 `sigstore: skipped`。传 `-InstallCosign` 可顺手装上 cosign（winget 可用时装 `Sigstore.Cosign` 包，否则下载官方 `cosign-windows-amd64.exe` 并用 `cosign_checksums.txt` 校验后放到 `%LOCALAPPDATA%\Programs\cosign` 并加入 PATH）；之后 `ffr update` 会自动校验 Release 签名。

完成后重启 Claude Desktop / Codex / CC Switch 即可加载。

参数：`-Exe <路径>`（用指定二进制）、`-NoBuild`、`-SkipClaude`、`-SkipCodex`、`-SkipCcSwitch`、`-SkipPath`、`-InstallDir <目录>`、`-ClaudeConfig <文件>`、`-CodexConfig <文件>`、`-CcSwitchDb <文件>`、`-RequireClaude`、`-RequireCodex`、`-RequireCcSwitch`、`-Strict`、`-PromptMissing`、`-InstallCosign`。安装器细节与边界情况：[docs/SAFETY.md](docs/SAFETY.md#installer-installps1)（英文）。

<details>
<summary>部署提示词（直接发给你的 AI）</summary>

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
   没安装的 harness 会打印提示后跳过（退出码 0）；要三个都强制存在就加 -Strict；要顺手装 Sigstore cosign 就加 -InstallCosign。
4. 验证安装输出显示 "ff 1.0.3-rust"（& "$env:LOCALAPPDATA\Programs\ffr\ffr.exe" --version），
   并且配置里出现 mcpServers.ff / [mcp_servers.ff]，command 指向 …\ffr.exe、args 为 ["mcp"]
   （CC Switch 中 ff 也已对 Codex 启用）。
5. 完成后提醒我完全退出并重启 Claude Desktop / Codex / CC Switch，然后确认 ff MCP 已连接且有 37 个工具
   （随便 ls 一个目录即可验证）。
```

</details>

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

- **安全替换**：清单里的 exe 只接受纯文件名，大小有界（≤64 MiB），在触碰现有二进制前校验大小 + SHA-256。旧二进制保留为 `ffr.exe.bak-<old-sha8>`，新文件先暂存到 exe 同目录再改名就位（失败自动回滚）。状态文件在 `%LOCALAPPDATA%\ffr\update.json`（可用 `FFR_UPDATE_STATE` 覆盖），带锁防止并发更新。下载用系统 `curl.exe`，读取 Windows 系统代理（或 `HTTPS_PROXY`/`ALL_PROXY`），并带 `--ssl-no-revoke` 兼容受限网络（仍校验证书链）。
- **Sigstore**：找到 `cosign`（`FFR_COSIGN` 或 `PATH`）时，会用本仓库 Release workflow 的身份（`https://github.com/taichiia/ffr-mcp/.github/workflows/release.yml@refs/tags/v*`，OIDC 签发者 `https://token.actions.githubusercontent.com`）验证 exe 的 `.sigstore.json` 签名包；`--sigstore` 把校验设为强制。没有 cosign 时仍校验 SHA-256，结果记为 `skipped`。`install.ps1 -InstallCosign` 可在缺失时帮你装好 cosign（winget 的 `Sigstore.Cosign` 包，或经校验的 GitHub Release 二进制）。
- **后台检查与 MCP 工具**：`ffr mcp` 启动 4 秒后最多每 24 小时检查一次清单（仅向 stderr 输出提示；用 `FFR_NO_UPDATE_CHECK=1` 关闭）—— 自动应用默认关闭（`ffr update --auto on` 或 `FFR_AUTO_UPDATE=1` 开启）。MCP `update` 工具提供相同动作。`FFR_UPDATE_BASE_URL` 可指向镜像（`https://`，测试可用 localhost http）。更新会替换磁盘上的 exe，重启 MCP 客户端后生效。

<details>
<summary>手动校验下载的 Release</summary>

```powershell
cosign verify-blob --bundle ffr.exe.sigstore.json `
  --certificate-identity-regexp '^https://github\.com/taichiia/ffr-mcp/\.github/workflows/release\.yml@refs/tags/v[0-9]' `
  --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' ffr.exe
(Get-FileHash .\ffr.exe -Algorithm SHA256).Hash.ToLower() -eq ((Get-Content .\ffr.exe.sha256) -split '\s+')[0]
gh attestation verify ffr.exe --repo taichiia/ffr-mcp
```

</details>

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

## 环境要求与构建

- **Windows 10/11 x64**（主要目标）。CLI 文件/搜索工具也能在 Unix 编译；主机侧工具仅 Windows，其他平台返回 "Windows only"。
- **运行**：零运行时 —— 单个 ~4 MB exe。
- **构建**：Rust stable（在 1.98 上测试）+ MSVC 链接器（VS 2022 Build Tools），目标 `x86_64-pc-windows-msvc`。
- **测试**：Python 3.11+（用到 `tomllib`；缺失时给出明确报错）。

```powershell
cargo build --locked --release --target x86_64-pc-windows-msvc
# -> target\x86_64-pc-windows-msvc\release\ffr.exe
```

`--locked` 按 `Cargo.lock` 锁定依赖版本构建。发布二进制未做 Authenticode 签名，SmartScreen 可能提示；每个 Release 都提供 SHA-256 校验和、无密钥 Sigstore 签名包与 GitHub 构建来源证明（见下文 **自更新与 Sigstore 校验**）。`.cargo/config.toml` 给 8 个只有主机侧工具才用到的 DLL 加了 MSVC `/DELAYLOAD` 链接参数，把启动从 ~17 ms 降到 ~10 ms，行为不变；不需要可删掉该文件。

## 安全与行为说明

- **无确认提示**：主机侧工具以你的用户权限执行，和你在终端里跑的脚本一样。对 `rm`、`mv`、`write` 请自觉谨慎。
- `rm` 默认永久删除（`trash=true` 进回收站）；`mv` 不静默覆盖（需 `force`）；`write` 补丁为字节级、原子写入（`append` 除外）；`--state` 文件带魔数，拒绝覆盖其它文件。
- 长任务有界且可取消：`grep`/`read` 流式输出、单行上限 4 MiB；`read --tail` 在有界窗口内反向扫描；`query` 有超时与单元格/输出上限；`--budget`/`--state` 可暂停续扫；拒绝设备/管道路径。
- MCP stdio 限制：请求行 ≤ 1 MiB、结果文本 ≤ 2 MiB（附截断标记）、`batch` ≤ 32 个调用（共享 2 MiB 预算）、`tools/call` 并发 ≤ 8；`notifications/cancelled` 可中止运行中的 `watch`/`run`/`fetch`，stdin EOF 会清理子进程树。
- `update` 只从 `https://` 下载（测试可用 localhost http），替换 `ffr.exe` 前校验清单、大小与 SHA-256，保留备份，未显式开启时绝不自动应用。

完整清单 —— 每个工具的上限、state/设备路径规则、Job Object 与 EOF 清理行为、MCP 协议细节与 `install.ps1` 内部机制 —— 见 **[docs/SAFETY.md](docs/SAFETY.md)**（英文）。

## 测试

```powershell
python tests/test_ffr.py target\x86_64-pc-windows-msvc\release\ffr.exe
```

166 项检查，覆盖 MCP 协议协商与加固（字节上限、截断、取消、stdin EOF 清理）、文件系统安全回归、安装器收敛与跳过/强制行为、自更新，以及 FFI 冒烟。需要 Windows 桌面会话，不需要管理员。完整清单见 [tests/test_ffr.py](tests/test_ffr.py) 与 [CHANGELOG](CHANGELOG.md)。

## 关键词 / Topics

`mcp` · `mcp-server` · `model-context-protocol` · `claude` · `claude-desktop` · `claude-code` · `codex` · `windows` · `rust` · `file-search` · `grep` · `filesystem` · `desktop-automation` · `ai-agents` · `tool-use` · `cli`

## 许可

[MIT](LICENSE)
