#requires -version 5.1
<#
.SYNOPSIS
    ffr one-click deploy (Windows 10/11 x64).

.DESCRIPTION
    1. Locates (or builds with cargo --locked) ffr.exe and verifies it runs
    2. Installs it to %LOCALAPPDATA%\Programs\ffr\ffr.exe and adds that folder to the user PATH
    3. Registers the "ff" MCP server in Claude Desktop's claude_desktop_config.json,
       Codex's ~\.codex\config.toml (edited via TOML parsing and re-verified) and
       CC Switch's mcp_servers table with enabled_codex = 1 (existing files are
       backed up first; other MCP servers are left untouched, and an existing
       [mcp_servers.ff] table is updated in place while preserving its extra keys).

    Requires Python 3.11+ (sqlite3 + tomllib) for the Codex/CC Switch steps.
    CC Switch registration is mandatory unless -SkipCcSwitch is passed.

    Restart Claude Desktop / Codex afterwards to load the server.

.PARAMETER Exe
    Use this ffr.exe instead of building / using the installed copy.

.PARAMETER NoBuild
    Never run cargo; fail if -Exe is not given and no installed copy exists.

.PARAMETER SkipCcSwitch
    Explicitly skip CC Switch registration (by default a missing database/Python is an error).

.PARAMETER CcSwitchDb
    Path to CC Switch's SQLite database (default: %USERPROFILE%\.cc-switch\cc-switch.db).
    The database must contain mcp_servers with an enabled_codex column.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File install.ps1 -Exe .\target\x86_64-pc-windows-msvc\release\ffr.exe -SkipCodex
#>
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\ffr'),
    [string]$Exe = '',
    [switch]$NoBuild,
    [string]$ClaudeConfig = '',
    [string]$CodexConfig = '',
    [switch]$SkipClaude,
    [switch]$SkipCodex,
    [switch]$SkipPath,
    [switch]$SkipCcSwitch,
    [string]$CcSwitchDb = ''
)

$ErrorActionPreference = 'Stop'

# Windows PowerShell 5.1 can inherit PowerShell 7's PSModulePath from CI/agent shells,
# which breaks autoloading of its own built-in modules (e.g. Get-FileHash).
$psHomeModules = $PSHOME + '\Modules'
if ($env:PSModulePath -notlike ($psHomeModules + '*')) {
    if ($env:PSModulePath) { $env:PSModulePath = $psHomeModules + ';' + $env:PSModulePath }
    else { $env:PSModulePath = $psHomeModules }
}
Import-Module -Name ($psHomeModules + '\Microsoft.PowerShell.Utility') -Force -ErrorAction SilentlyContinue

function Say([string]$m) { Write-Host "[ffr] $m" }

function Get-FfrVersion([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "ffr.exe not found: $Path"
    }
    $out = & $Path --version 2>$null
    $code = $LASTEXITCODE
    if ($code -ne 0) {
        throw "not a working ffr executable (--version exit code $code): $Path"
    }
    $text = (@($out) -join "`n").Trim()
    if ($text -notmatch '^ff\s+\S+') {
        throw "unexpected --version output from $Path`: '$text'"
    }
    return $text
}

function Backup-FileUnique([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $base = $Path + '.bak-' + (Get-Date -Format 'yyyyMMdd-HHmmss')
    $candidate = $base
    $i = 1
    while (Test-Path -LiteralPath $candidate) {
        $candidate = $base + '-' + $i
        $i += 1
    }
    Copy-Item -LiteralPath $Path -Destination $candidate -Force
}

$script:InstallerPython = $null
$script:InstallerPythonArgs = @()
function Get-InstallerPython {
    if ($script:InstallerPython) { return $script:InstallerPython }
    $cands = @(
        @('python'),
        @('python3'),
        @('py', '-3')
    )
    $probe = 'import sys, sqlite3, tomllib; raise SystemExit(0 if sys.version_info >= (3, 11) else 1)'
    foreach ($cand in $cands) {
        $exeName = $cand[0]
        $cmd = Get-Command $exeName -ErrorAction SilentlyContinue | Where-Object { $_.CommandType -eq 'Application' } | Select-Object -First 1
        if (-not $cmd) { continue }
        $prefix = @()
        if ($cand.Count -gt 1) { $prefix = @($cand[1..($cand.Count - 1)]) }
        $probeArgs = @()
        $probeArgs += $prefix
        $probeArgs += @('-c', $probe)
        & $cmd.Source @probeArgs 2>$null | Out-Null
        if ($LASTEXITCODE -eq 0) {
            $script:InstallerPython = $cmd.Source
            $script:InstallerPythonArgs = $prefix
            return $cmd.Source
        }
    }
    throw 'No working Python 3.11+ (sqlite3 + tomllib) found; required for TOML-safe Codex config updates and CC Switch registration. Install Python 3.11+, or pass -SkipCodex / -SkipCcSwitch explicitly.'
}

$script:HelperExitCode = 1
function Invoke-InstallerPythonHelper([string[]]$HelperArgs) {
    $py = Get-InstallerPython
    $all = @()
    if ($script:InstallerPythonArgs.Count -gt 0) { $all += $script:InstallerPythonArgs }
    $all += $HelperArgs
    & $py @all
    $script:HelperExitCode = $LASTEXITCODE
}

# ---- 1. find / build / verify ffr.exe ----------------------------------------
$repo = $PSScriptRoot
if (-not $Exe) {
    if ($NoBuild) {
        $cand = Join-Path $InstallDir 'ffr.exe'
        if (Test-Path -LiteralPath $cand) {
            $Exe = $cand
            Say "using installed: $cand"
        } else {
            throw "No -Exe given and no installed ffr.exe at $cand (with -NoBuild)."
        }
    } else {
        $target = Join-Path $repo 'target\x86_64-pc-windows-msvc\release\ffr.exe'
        if (-not (Test-Path -LiteralPath $target)) {
            Say 'building: cargo build --locked --release --target x86_64-pc-windows-msvc ...'
            if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
                throw 'cargo not found. Install Rust (https://rustup.rs) + VS Build Tools, or pass -Exe <path-to-ffr.exe>.'
            }
            Push-Location $repo
            try {
                & cargo build --locked --release --target x86_64-pc-windows-msvc
                if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
            } finally { Pop-Location }
        }
        $Exe = $target
    }
}
if (-not (Test-Path -LiteralPath $Exe)) { throw "ffr.exe not found: $Exe" }
$Exe = (Resolve-Path -LiteralPath $Exe).Path
$srcVersion = Get-FfrVersion $Exe

# ---- 2. install ---------------------------------------------------------------
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$dest = Join-Path $InstallDir 'ffr.exe'
if ($Exe -ne $dest) {
    try { Copy-Item -LiteralPath $Exe -Destination $dest -Force }
    catch { throw "Cannot write $dest ($($_.Exception.Message)). Close Claude Desktop / Codex if they are using it, then re-run." }
    $h1 = (Get-FileHash -Algorithm SHA256 -LiteralPath $Exe).Hash
    $h2 = (Get-FileHash -Algorithm SHA256 -LiteralPath $dest).Hash
    if ($h1 -ne $h2) { throw "installed copy checksum mismatch: $dest" }
}
$destVersion = Get-FfrVersion $dest
Say "installed: $dest ($destVersion)"

if (-not $SkipPath) {
    $cur = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($null -eq $cur) { $cur = '' }
    $normDir = $InstallDir.Trim().Trim('"').TrimEnd('\')
    $entries = @()
    if ($cur) { $entries = @($cur -split ';' | Where-Object { $_ -ne '' }) }
    $present = $false
    foreach ($e in $entries) {
        $n = $e.Trim().Trim('"').TrimEnd('\')
        if ($n -ieq $normDir) { $present = $true; break }
    }
    if (-not $present) {
        $newPath = (@($entries) + $InstallDir) -join ';'
        if ($newPath.Length -gt 32767) {
            throw 'User PATH would exceed 32767 characters; shorten it or pass -SkipPath.'
        }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Say "added to user PATH: $InstallDir (new terminals only)"
    }
}

$utf8 = New-Object System.Text.UTF8Encoding($false)

# ---- 3. Claude Desktop config -------------------------------------------------
if (-not $SkipClaude) {
    $cc = $ClaudeConfig
    if (-not $cc) {
        $cands = @(
            (Join-Path $env:APPDATA 'Claude\claude_desktop_config.json'),
            (Join-Path $env:LOCALAPPDATA 'Claude\claude_desktop_config.json')
        )
        $cc = $cands | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
        if (-not $cc) { $cc = $cands[0] }  # create the standard location
    }
    $cfg = $null
    if (Test-Path -LiteralPath $cc) {
        Backup-FileUnique $cc
        $raw = Get-Content -LiteralPath $cc -Raw -Encoding UTF8
        if ($raw -and $raw.Trim()) {
            try { $parsed = $raw | ConvertFrom-Json } catch { throw "Cannot parse $cc as JSON: $($_.Exception.Message)" }
            if ($null -eq $parsed -or -not ($parsed -is [System.Management.Automation.PSCustomObject])) {
                throw "Claude config top-level JSON must be an object: $cc"
            }
            $cfg = $parsed
        }
    }
    if ($null -eq $cfg) { $cfg = [pscustomobject]@{} }
    $hasServers = $cfg.PSObject.Properties.Name -contains 'mcpServers'
    if ($hasServers) {
        $ms = $cfg.mcpServers
        if ($null -eq $ms -or -not ($ms -is [System.Management.Automation.PSCustomObject])) {
            throw "Claude config mcpServers must be a JSON object: $cc"
        }
    } else {
        $cfg | Add-Member -NotePropertyName mcpServers -NotePropertyValue ([pscustomobject]@{})
    }
    $entry = [pscustomobject]@{ command = $dest; args = @('mcp') }
    if ($cfg.mcpServers.PSObject.Properties.Name -contains 'ff') {
        $cfg.mcpServers.ff = $entry
    } else {
        $cfg.mcpServers | Add-Member -NotePropertyName ff -NotePropertyValue $entry
    }
    $parent = Split-Path -Parent $cc
    if ($parent) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
    [IO.File]::WriteAllText($cc, ($cfg | ConvertTo-Json -Depth 32), $utf8)
    try {
        $back = (Get-Content -LiteralPath $cc -Raw -Encoding UTF8) | ConvertFrom-Json
    } catch {
        throw "Claude config verification failed (invalid JSON after write): $cc"
    }
    if ($null -eq $back -or -not ($back.mcpServers -is [System.Management.Automation.PSCustomObject])) {
        throw "Claude config verification failed (mcpServers missing): $cc"
    }
    if ($back.mcpServers.ff.command -ne $dest -or (@($back.mcpServers.ff.args) -join ',') -ne 'mcp') {
        throw "Claude config verification failed: $cc"
    }
    Say "Claude Desktop config updated and verified: $cc  (restart Claude Desktop to load)"
}

# ---- 4. Codex config ----------------------------------------------------------
if (-not $SkipCodex) {
    $cx = $CodexConfig
    if (-not $cx) { $cx = Join-Path $env:USERPROFILE '.codex\config.toml' }
    $cxDir = Split-Path -Parent $cx
    if ((Test-Path -LiteralPath $cx) -or (Test-Path -LiteralPath $cxDir)) {
        $helper = Join-Path $repo 'install_helper.py'
        if (-not (Test-Path -LiteralPath $helper)) { throw "Installer helper not found: $helper" }
        if (Test-Path -LiteralPath $cx) { Backup-FileUnique $cx }
        $hargs = @($helper, 'codex', $cx, $dest)
        $helperOut = @(Invoke-InstallerPythonHelper -HelperArgs $hargs)
        if ($script:HelperExitCode -ne 0) { throw "Codex config update failed for $cx" }
        Say "Codex config $(($helperOut -join '')) and verified: $cx  (restart Codex to load)"
    } else {
        Say "Codex not found (no $cxDir) - skipped; see README for the TOML snippet."
    }
}

# ---- 5. CC Switch registration ------------------------------------------------
# Local convention: every MCP server is listed in both Codex and CC Switch, with
# enabled_codex = 1. A missing database/Python/column is an error by default;
# only an explicit -SkipCcSwitch bypasses this step. The helper upserts just the
# ff row (preserving existing enabled flags and other rows) and verifies read-back.
if (-not $SkipCcSwitch) {
    $db = $CcSwitchDb
    if (-not $db) { $db = Join-Path $env:USERPROFILE '.cc-switch\cc-switch.db' }
    if (-not (Test-Path -LiteralPath $db)) {
        throw "CC Switch database not found: $db (policy requires Codex + CC Switch registration with enabled_codex=1; pass -SkipCcSwitch to skip explicitly)"
    }
    $helper = Join-Path $repo 'install_helper.py'
    if (-not (Test-Path -LiteralPath $helper)) { throw "Installer helper not found: $helper" }
    $cargs = @($helper, 'ccswitch', $db, $dest)
    $null = @(Invoke-InstallerPythonHelper -HelperArgs $cargs)
    if ($script:HelperExitCode -ne 0) { throw "CC Switch registration failed for $db" }
    Say "CC Switch updated and verified: $db  (ff -> $dest; enabled_codex = 1)"
}

Say 'done. Restart Claude Desktop / Codex / CC Switch to load the ff MCP server.'
Say 'CLI: open a new terminal and run: ffr --version'
