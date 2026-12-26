#requires -version 5.1
<#
.SYNOPSIS
    ffr one-click deploy (Windows 10/11 x64).

.DESCRIPTION
    1. Locates (or builds with cargo) ffr.exe
    2. Installs it to %LOCALAPPDATA%\Programs\ffr\ffr.exe and adds that folder to the user PATH
    3. Registers the "ff" MCP server in Claude Desktop's claude_desktop_config.json,
       Codex's ~\.codex\config.toml and (when Python + CC Switch exist) CC Switch's
       mcp_servers table (existing files are backed up first; other MCP servers are
       left untouched, and an existing [mcp_servers.ff] block is converged to the
       current install path instead of being left stale)

    Restart Claude Desktop / Codex afterwards to load the server.

.PARAMETER Exe
    Use this ffr.exe instead of building / using the installed copy.

.PARAMETER NoBuild
    Never run cargo; fail if -Exe is not given and no installed copy exists.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File install.ps1

.PARAMETER SkipCcSwitch
    Do not register the ff MCP server in CC Switch's mcp_servers table.

.PARAMETER CcSwitchDb
    Path to CC Switch's SQLite database (default: %USERPROFILE%\.cc-switch\cc-switch.db).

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
function Say([string]$m) { Write-Host "[ffr] $m" }

# ---- 1. find / build ffr.exe -------------------------------------------------
$repo = $PSScriptRoot
if (-not $Exe) {
    if ($NoBuild) {
        $cand = Join-Path $InstallDir 'ffr.exe'
        if (Test-Path -LiteralPath $cand) { $Exe = $cand; Say "using installed: $cand" }
        else { throw "No -Exe given and no installed ffr.exe at $cand (with -NoBuild)." }
    } else {
        $target = Join-Path $repo 'target\x86_64-pc-windows-msvc\release\ffr.exe'
        if (-not (Test-Path -LiteralPath $target)) {
            Say 'building: cargo build --release --target x86_64-pc-windows-msvc ...'
            if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
                throw 'cargo not found. Install Rust (https://rustup.rs) + VS Build Tools, or pass -Exe <path-to-ffr.exe>.'
            }
            Push-Location $repo
            try {
                & cargo build --release --target x86_64-pc-windows-msvc
                if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
            } finally { Pop-Location }
        }
        $Exe = $target
    }
}
if (-not (Test-Path -LiteralPath $Exe)) { throw "ffr.exe not found: $Exe" }
$Exe = (Resolve-Path -LiteralPath $Exe).Path

# ---- 2. install ---------------------------------------------------------------
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$dest = Join-Path $InstallDir 'ffr.exe'
if ($Exe -ne $dest) {
    try { Copy-Item -LiteralPath $Exe -Destination $dest -Force }
    catch { throw "Cannot write $dest ($($_.Exception.Message)). Close Claude Desktop / Codex if they are using it, then re-run." }
}
Say "installed: $dest"
Say (& $dest --version)

if (-not $SkipPath) {
    $cur = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($null -eq $cur) { $cur = '' }
    if (($cur -split ';') -notcontains $InstallDir) {
        [Environment]::SetEnvironmentVariable('Path', ($cur.TrimEnd(';') + ';' + $InstallDir).TrimStart(';'), 'User')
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
        Copy-Item -LiteralPath $cc -Destination ($cc + '.bak-' + (Get-Date -Format 'yyyyMMdd-HHmmss')) -Force
        $raw = Get-Content -LiteralPath $cc -Raw -Encoding UTF8
        if ($raw -and $raw.Trim()) {
            try { $cfg = $raw | ConvertFrom-Json } catch { throw "Cannot parse $cc as JSON: $($_.Exception.Message)" }
        }
    }
    if ($null -eq $cfg) { $cfg = New-Object psobject }
    if (-not ($cfg.PSObject.Properties.Name -contains 'mcpServers')) {
        $cfg | Add-Member -NotePropertyName mcpServers -NotePropertyValue (New-Object psobject)
    }
    $entry = [pscustomobject]@{ command = $dest; args = @('mcp') }
    if ($cfg.mcpServers.PSObject.Properties.Name -contains 'ff') {
        $cfg.mcpServers.ff = $entry
    } else {
        $cfg.mcpServers | Add-Member -NotePropertyName ff -NotePropertyValue $entry
    }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $cc) | Out-Null
    [IO.File]::WriteAllText($cc, ($cfg | ConvertTo-Json -Depth 32), $utf8)
    $back = (Get-Content -LiteralPath $cc -Raw -Encoding UTF8) | ConvertFrom-Json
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
        $exeToml = ($dest -replace '\\', '/') -replace '"', '\"'
        $txt = ''
        if (Test-Path -LiteralPath $cx) {
            Copy-Item -LiteralPath $cx -Destination ($cx + '.bak-' + (Get-Date -Format 'yyyyMMdd-HHmmss')) -Force
            $raw = Get-Content -LiteralPath $cx -Raw -Encoding UTF8
            if ($null -ne $raw) { $txt = $raw }
        }
        $block = "[mcp_servers.ff]`ncommand = `"$exeToml`"`nargs = [`"mcp`"]`n"
        $rx = [regex]'(?ms)^[ \t]*\[mcp_servers\.ff\][ \t]*\r?\n.*?(?=^[ \t]*\[|\z)'
        $mm = $rx.Match($txt)
        if ($mm.Success) {
            # Replace only our own table so a re-install (or a new InstallDir) converges.
            $tail = $txt.Substring($mm.Index + $mm.Length)
            $sep = ''
            if ($tail.Length -gt 0) { $sep = "`n" }
            $new = $txt.Substring(0, $mm.Index) + $block + $sep + $tail
            $action = 'updated'
        } elseif ([string]::IsNullOrWhiteSpace($txt)) {
            $new = $block
            $action = 'created'
        } else {
            $new = $txt.TrimEnd() + "`n`n" + $block
            $action = 'added'
        }
        New-Item -ItemType Directory -Force -Path $cxDir | Out-Null
        [IO.File]::WriteAllText($cx, $new, $utf8)
        $check = Get-Content -LiteralPath $cx -Raw -Encoding UTF8
        $cm = [regex]::Match($check, '(?ms)^[ \t]*\[mcp_servers\.ff\][ \t]*\r?\n.*?(?=^[ \t]*\[|\z)')
        $wantRe = '(?m)^\s*command\s*=\s*"' + [regex]::Escape($exeToml) + '"'
        if (-not $cm.Success -or $cm.Value -notmatch $wantRe) {
            throw "Codex config verification failed: $cx does not have [mcp_servers.ff] command = `"$exeToml`""
        }
        Say "Codex config $action and verified: $cx  (restart Codex to load)"
    } else {
        Say "Codex not found (no $cxDir) - skipped; see README for the TOML snippet."
    }
}

# ---- 5. CC Switch registration ------------------------------------------------
# Local convention: every MCP server is listed in both Codex and CC Switch, with
# enabled_codex = 1. CC Switch stores an SQLite DB; use Python's sqlite3 to upsert
# the ff row (leaving every other row and its enabled flags untouched).
if (-not $SkipCcSwitch) {
    $db = $CcSwitchDb
    if (-not $db) { $db = Join-Path $env:USERPROFILE '.cc-switch\cc-switch.db' }
    if (-not (Test-Path -LiteralPath $db)) {
        Say "CC Switch database not found ($db) - skipped"
    } else {
        $py = $null
        foreach ($cand in @('python', 'python3', 'py')) {
            $cmd = Get-Command $cand -ErrorAction SilentlyContinue | Where-Object { $_.CommandType -eq 'Application' } | Select-Object -First 1
            if (-not $cmd) { continue }
            & $cmd.Source -c "import sqlite3" 2>$null | Out-Null
            if ($LASTEXITCODE -eq 0) { $py = $cmd.Source; break }
        }
        if (-not $py) {
            Say "No working Python (with sqlite3) found - skipped CC Switch registration; add ff manually"
        } else {
            $pyLines = @(
                'import json, sqlite3, sys',
                'db, exe = sys.argv[1], sys.argv[2]',
                'cfg = json.dumps({"type": "stdio", "command": exe, "args": ["mcp"]}, separators=(",", ":"))',
                'con = sqlite3.connect(db, timeout=10)',
                'try:',
                '    cols = [r[1] for r in con.execute("PRAGMA table_info(mcp_servers)").fetchall()]',
                '    if not cols:',
                '        raise SystemExit("mcp_servers table missing in " + db)',
                '    row = con.execute("SELECT id FROM mcp_servers WHERE id = ?", ("ff",)).fetchone()',
                '    if row:',
                '        con.execute("UPDATE mcp_servers SET name = ?, server_config = ? WHERE id = ?", ("ff", cfg, "ff"))',
                '    else:',
                '        fields = [("id", "ff"), ("name", "ff"), ("server_config", cfg)]',
                '        if "enabled_codex" in cols:',
                '            fields.append(("enabled_codex", 1))',
                '        names = ", ".join(k for k, _ in fields)',
                '        marks = ", ".join("?" for _ in fields)',
                '        con.execute("INSERT INTO mcp_servers (" + names + ") VALUES (" + marks + ")", [v for _, v in fields])',
                '    if "enabled_codex" in cols:',
                '        con.execute("UPDATE mcp_servers SET enabled_codex = 1 WHERE id = ?", ("ff",))',
                '    con.commit()',
                '    if "enabled_codex" in cols:',
                '        got = con.execute("SELECT server_config, enabled_codex FROM mcp_servers WHERE id = ?", ("ff",)).fetchone()',
                '    else:',
                '        got = con.execute("SELECT server_config, 1 FROM mcp_servers WHERE id = ?", ("ff",)).fetchone()',
                '    if not got:',
                '        raise SystemExit("verification failed: ff row missing")',
                '    try:',
                '        parsed = json.loads(got[0])',
                '    except Exception as e:',
                '        raise SystemExit("verification failed: bad server_config JSON: %s" % e)',
                '    if parsed.get("command") != exe or parsed.get("args") != ["mcp"] or parsed.get("type") != "stdio":',
                '        raise SystemExit("verification failed: server_config mismatch: %r" % parsed)',
                '    if "enabled_codex" in cols and not got[1]:',
                '        raise SystemExit("verification failed: enabled_codex is not 1 for ff")',
                'finally:',
                '    con.close()'
            )
            $tmpPy = Join-Path ([IO.Path]::GetTempPath()) ('ffr-ccswitch-' + [guid]::NewGuid().ToString('N') + '.py')
            try {
                [IO.File]::WriteAllText($tmpPy, ($pyLines -join "`n"), $utf8)
                & $py $tmpPy $db $dest
                if ($LASTEXITCODE -ne 0) { throw "CC Switch registration failed for $db" }
            } finally {
                Remove-Item -LiteralPath $tmpPy -Force -ErrorAction SilentlyContinue
            }
            Say "CC Switch updated and verified: $db  (ff -> $dest; enabled_codex = 1)"
        }
    }
}

Say 'done. Restart Claude Desktop / Codex / CC Switch to load the ff MCP server.'
Say 'CLI: open a new terminal and run: ffr --version'
