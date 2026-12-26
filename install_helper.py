#!/usr/bin/env python3
"""Helper for install.ps1: TOML-safe Codex config update + CC Switch SQLite upsert.

Usage:
  python install_helper.py codex <config.toml> <ffr.exe path>
  python install_helper.py ccswitch <cc-switch.db> <ffr.exe path>

The Codex editor never uses regex replacement: it scans top-level TOML table
headers while skipping comments and (multi-line) strings, replaces only the
real [mcp_servers.ff] table, then reparses with tomllib and verifies both the
ff command/args and that nothing else in the config changed.
"""
import json
import os
import sqlite3
import sys
import tempfile
import tomllib
from copy import deepcopy


def fail(msg, code=1):
    print("install_helper: " + msg, file=sys.stderr)
    raise SystemExit(code)


# --------------------------------------------------------------------------- #
# TOML helpers
# --------------------------------------------------------------------------- #
def _parse_key_path(raw):
    """Parse a dotted TOML key (bare, 'literal' or "basic" quoted) into a tuple."""
    parts = []
    i = 0
    n = len(raw)
    while i < n:
        while i < n and raw[i] in " \t":
            i += 1
        if i >= n:
            break
        c = raw[i]
        if c == '"':
            j = i + 1
            buf = []
            closed = False
            while j < n:
                ch = raw[j]
                if ch == "\\":
                    if j + 1 >= n:
                        return None
                    nxt = raw[j + 1]
                    if nxt == "n":
                        buf.append("\n")
                    elif nxt == "t":
                        buf.append("\t")
                    elif nxt == "r":
                        buf.append("\r")
                    elif nxt in ('"', "\\"):
                        buf.append(nxt)
                    elif nxt == "u" and j + 6 <= n:
                        try:
                            buf.append(chr(int(raw[j + 2:j + 6], 16)))
                        except ValueError:
                            return None
                        j += 4
                    else:
                        buf.append(nxt)
                    j += 2
                    continue
                if ch == '"':
                    closed = True
                    break
                buf.append(ch)
                j += 1
            if not closed:
                return None
            parts.append("".join(buf))
            i = j + 1
        elif c == "'":
            j = raw.find("'", i + 1)
            if j < 0:
                return None
            parts.append(raw[i + 1:j])
            i = j + 1
        else:
            j = i
            while j < n and (raw[j].isalnum() or raw[j] in "_-"):
                j += 1
            if j == i:
                return None
            parts.append(raw[i:j])
            i = j
        while i < n and raw[i] in " \t":
            i += 1
        if i < n:
            if raw[i] != ".":
                return None
            i += 1
    return tuple(parts) if parts else None


def _find_tables(text):
    """Return [(line_start, path_tuple)] for real top-level TOML table headers.

    Headers inside comments, single-line strings, multi-line strings and
    multi-line arrays/inline tables are ignored.
    """
    headers = []
    n = len(text)
    i = 0
    depth = 0
    mode = "normal"  # normal | basic | lit | ml_basic | ml_lit
    while i < n:
        at_line_start = i == 0 or text[i - 1] == "\n"
        if at_line_start and mode == "normal" and depth == 0:
            j = text.find("\n", i)
            if j < 0:
                j = n
            line = text[i:j]
            stripped = line.lstrip(" \t")
            if stripped.startswith("["):
                body = stripped[1:]
                is_array = body.startswith("[")
                if is_array:
                    body = body[1:]
                k = 0
                quote = None
                end_k = -1
                while k < len(body):
                    ch = body[k]
                    if quote == '"':
                        if ch == "\\":
                            k += 2
                            continue
                        if ch == '"':
                            quote = None
                    elif quote == "'":
                        if ch == "'":
                            quote = None
                    else:
                        if ch == '"' or ch == "'":
                            quote = ch
                        elif ch == "]":
                            if is_array:
                                if k + 1 < len(body) and body[k + 1] == "]":
                                    end_k = k
                                    break
                            else:
                                end_k = k
                                break
                    k += 1
                if end_k >= 0:
                    path = _parse_key_path(body[:end_k].strip())
                    if path is not None:
                        headers.append((i, path))
                        i = j + 1 if j < n else n
                        continue
        ch = text[i]
        if mode == "normal":
            if ch == "#":
                j = text.find("\n", i)
                i = n if j < 0 else j + 1
                continue
            if text.startswith('"""', i):
                mode = "ml_basic"
                i += 3
                continue
            if text.startswith("'''", i):
                mode = "ml_lit"
                i += 3
                continue
            if ch == '"':
                mode = "basic"
                i += 1
                continue
            if ch == "'":
                mode = "lit"
                i += 1
                continue
            if ch in "[{":
                depth += 1
            elif ch in "]}":
                depth = max(0, depth - 1)
            i += 1
        elif mode == "basic":
            if ch == "\\":
                i += 2
                continue
            if ch in ('"', "\n"):
                mode = "normal"
            i += 1
        elif mode == "lit":
            if ch in ("'", "\n"):
                mode = "normal"
            i += 1
        elif mode == "ml_basic":
            if ch == "\\":
                i += 2
                continue
            if text.startswith('"""', i):
                mode = "normal"
                i += 3
                continue
            i += 1
        else:  # ml_lit
            if text.startswith("'''", i):
                mode = "normal"
                i += 3
                continue
            i += 1
    return headers


def _strip_ff(data):
    d = deepcopy(data)
    ms = d.get("mcp_servers")
    if isinstance(ms, dict):
        if "ff" in ms:
            del ms["ff"]
        if not ms:
            del d["mcp_servers"]
    return d


def _ff_extra(data):
    ms = data.get("mcp_servers")
    ff = ms.get("ff") if isinstance(ms, dict) else None
    if not isinstance(ff, dict):
        return {}
    out = deepcopy(ff)
    out.pop("command", None)
    out.pop("args", None)
    return out


def _skip_toml_value(body, i):
    """Return index just after the newline ending the value starting at i."""
    n = len(body)
    mode = "normal"
    depth = 0
    while i < n:
        ch = body[i]
        if mode == "normal":
            if ch == "\r":
                i += 1
                continue
            if ch == "\n":
                if depth == 0:
                    return i + 1
                i += 1
                continue
            if ch == "#":
                j = body.find("\n", i)
                if j < 0:
                    return n
                i = j
                continue
            if body.startswith('"' * 3, i):
                mode = "ml_basic"
                i += 3
                continue
            if body.startswith("'" * 3, i):
                mode = "ml_lit"
                i += 3
                continue
            if ch == '"':
                mode = "basic"
                i += 1
                continue
            if ch == "'":
                mode = "lit"
                i += 1
                continue
            if ch in "[{":
                depth += 1
            elif ch in "]}":
                depth = max(0, depth - 1)
            i += 1
        elif mode == "basic":
            if ch == "\\":
                i += 2
                continue
            if ch in ('"', "\n"):
                mode = "normal"
            i += 1
        elif mode == "lit":
            if ch in ("'", "\n"):
                mode = "normal"
            i += 1
        elif mode == "ml_basic":
            if ch == "\\":
                i += 2
                continue
            if body.startswith('"' * 3, i):
                mode = "normal"
                i += 3
                continue
            i += 1
        else:  # ml_lit
            if body.startswith("'" * 3, i):
                mode = "normal"
                i += 3
                continue
            i += 1
    return n


def _find_assignment(line):
    """For a TOML line, return (raw_key, eq_index) for a top-level assignment."""
    n = len(line)
    i = 0
    while i < n and line[i] in " \t":
        i += 1
    if i >= n or line[i] in "#\r\n":
        return None
    start = i
    quote = None
    while i < n:
        ch = line[i]
        if quote == '"':
            if ch == "\\":
                i += 2
                continue
            if ch == '"':
                quote = None
            i += 1
            continue
        if quote == "'":
            if ch == "'":
                quote = None
            i += 1
            continue
        if ch in ('"', "'"):
            quote = ch
            i += 1
            continue
        if ch == "#":
            return None
        if ch == "=":
            return line[start:i].strip(), i
        i += 1
    return None


def _filter_ff_body(body, drop=("command", "args")):
    """Keep every top-level table entry except the dropped keys (raw text)."""
    drop_keys = {(k,) for k in drop}
    out = []
    i = 0
    n = len(body)
    while i < n:
        j = i
        while j < n and body[j] in " \t":
            j += 1
        if j >= n:
            out.append(body[i:])
            break
        if body[j] in "\r\n":
            k = j + 1
            if body[j] == "\r" and k < n and body[k] == "\n":
                k += 1
            out.append(body[i:k])
            i = k
            continue
        if body[j] == "#":
            k = body.find("\n", j)
            if k < 0:
                out.append(body[i:])
                break
            out.append(body[i:k + 1])
            i = k + 1
            continue
        line_end = body.find("\n", j)
        if line_end < 0:
            line_end = n
        line = body[j:line_end]
        found = _find_assignment(line)
        if found is None:
            k = line_end + (1 if line_end < n else 0)
            out.append(body[i:k])
            i = k
            continue
        raw_key, eq = found
        key = _parse_key_path(raw_key)
        end = _skip_toml_value(body, j + eq + 1)
        if key is not None and key in drop_keys:
            i = end
            continue
        out.append(body[i:end])
        i = end
    return "".join(out)


def cmd_codex(cfg_path, exe):
    content = b""
    if os.path.exists(cfg_path):
        with open(cfg_path, "rb") as f:
            content = f.read()
    try:
        text = content.decode("utf-8-sig")
    except UnicodeDecodeError as e:
        fail("cannot decode %s as UTF-8: %s" % (cfg_path, e))
    old_data = {}
    if text.strip():
        try:
            old_data = tomllib.loads(text)
        except tomllib.TOMLDecodeError as e:
            fail("cannot parse %s as TOML (refusing to edit): %s" % (cfg_path, e))
    headers = _find_tables(text)
    target = ("mcp_servers", "ff")
    matches = [h for h in headers if h[1] == target]
    if len(matches) > 1:
        fail("%s has duplicate [mcp_servers.ff] tables; fix it manually" % cfg_path)
    eol = "\r\n" if "\r\n" in text else "\n"
    exe_val = exe.replace("\\", "/")
    esc = exe_val.replace('"', '\\"')
    block = eol.join([
        "[mcp_servers.ff]",
        'command = "%s"' % esc,
        'args = ["mcp"]',
    ]) + eol
    if matches:
        start = matches[0][0]
        next_starts = [h[0] for h in headers if h[0] > start]
        end = min(next_starts) if next_starts else len(text)
        hdr_nl = text.find("\n", start)
        body_start = (hdr_nl + 1) if 0 <= hdr_nl < end else end
        old_body = text[body_start:end]
        kept_body = _filter_ff_body(old_body)
        block = eol.join([
            "[mcp_servers.ff]",
            'command = "%s"' % esc,
            'args = ["mcp"]',
        ]) + eol + kept_body
        tail = text[end:]
        sep = eol if tail and not block.endswith(("\n\n", "\r\n\r\n")) else ""
        new_text = text[:start] + block + sep + tail
        action = "updated"
    elif not text.strip():
        new_text = block
        action = "created"
    else:
        base = text.rstrip("\r\n")
        new_text = base + eol + eol + block
        action = "added"
    try:
        new_data = tomllib.loads(new_text)
    except tomllib.TOMLDecodeError as e:
        fail("internal error: generated TOML is invalid (%s); refusing to write" % e)
    ms = new_data.get("mcp_servers")
    ff = ms.get("ff") if isinstance(ms, dict) else None
    if not isinstance(ff, dict) or ff.get("command") != exe_val or ff.get("args") != ["mcp"]:
        fail("verification failed: reparsed [mcp_servers.ff] does not match the expected command/args")
    if _strip_ff(old_data) != _strip_ff(new_data):
        fail("verification failed: editing [mcp_servers.ff] would change unrelated config; refusing to write")
    if _ff_extra(old_data) != _ff_extra(new_data):
        fail("verification failed: editing [mcp_servers.ff] would drop or change extra keys; refusing to write")
    d = os.path.dirname(os.path.abspath(cfg_path)) or "."
    os.makedirs(d, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=".codex-", suffix=".tmp", dir=d)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as f:
            f.write(new_text)
        os.replace(tmp, cfg_path)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    try:
        with open(cfg_path, "rb") as f:
            rb = tomllib.loads(f.read().decode("utf-8-sig"))
        rff = rb.get("mcp_servers", {}).get("ff", {})
    except Exception as e:
        fail("verification failed: cannot re-read %s: %s" % (cfg_path, e))
    if not isinstance(rff, dict) or rff.get("command") != exe_val or rff.get("args") != ["mcp"]:
        fail("verification failed: %s read-back mismatch" % cfg_path)
    print(action)


# --------------------------------------------------------------------------- #
# CC Switch upsert
# --------------------------------------------------------------------------- #
def cmd_ccswitch(db_path, exe):
    if not os.path.isfile(db_path):
        fail("CC Switch database not found: %s" % db_path)
    con = sqlite3.connect(db_path, timeout=10)
    try:
        cols = [r[1] for r in con.execute("PRAGMA table_info(mcp_servers)").fetchall()]
        if not cols:
            fail("%s has no mcp_servers table" % db_path)
        for req in ("id", "name", "server_config", "enabled_codex"):
            if req not in cols:
                fail("%s.mcp_servers lacks required column %r (policy requires enabled_codex=1)" % (db_path, req))
        cfg = json.dumps({"type": "stdio", "command": exe, "args": ["mcp"]}, separators=(",", ":"))
        row = con.execute("SELECT id FROM mcp_servers WHERE id = ?", ("ff",)).fetchone()
        if row:
            con.execute(
                "UPDATE mcp_servers SET name = ?, server_config = ?, enabled_codex = 1 WHERE id = ?",
                ("ff", cfg, "ff"),
            )
        else:
            con.execute(
                "INSERT INTO mcp_servers (id, name, server_config, enabled_codex) VALUES (?, ?, ?, 1)",
                ("ff", "ff", cfg),
            )
        con.commit()
        got = con.execute(
            "SELECT name, server_config, enabled_codex FROM mcp_servers WHERE id = ?", ("ff",)
        ).fetchone()
        if not got:
            fail("verification failed: ff row missing after upsert")
        name, raw, enabled = got
        try:
            parsed = json.loads(raw)
        except Exception as e:
            fail("verification failed: bad server_config JSON: %s" % e)
        if name != "ff" or not isinstance(parsed, dict):
            fail("verification failed: unexpected ff row: %r" % (got,))
        if parsed.get("type") != "stdio" or parsed.get("command") != exe or parsed.get("args") != ["mcp"]:
            fail("verification failed: server_config mismatch: %r" % (parsed,))
        if int(enabled or 0) != 1:
            fail("verification failed: enabled_codex is not 1 for ff")
    except sqlite3.Error as e:
        fail("SQLite error on %s: %s" % (db_path, e))
    finally:
        con.close()
    print("ok")


def main(argv):
    if len(argv) != 4:
        fail("usage: install_helper.py codex|ccswitch <target> <ffr.exe>")
    cmd, target, exe = argv[1], argv[2], argv[3]
    if cmd == "codex":
        cmd_codex(target, exe)
    elif cmd == "ccswitch":
        cmd_ccswitch(target, exe)
    else:
        fail("unknown command: " + cmd)


if __name__ == "__main__":
    main(sys.argv)
