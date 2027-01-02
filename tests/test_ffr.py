#!/usr/bin/env python3
"""ffr integration tests: MCP protocol/schema + filesystem safety + FFI smoke.

Usage: python test_ffr.py <path\\to\\ffr.exe> [path-to-ffr.exe is required
unless an ffr.exe is on PATH]
Build first (cargo build --release --target x86_64-pc-windows-msvc) and pass
the resulting exe path.
"""
import hashlib
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
try:
    import tomllib
except ImportError:
    sys.exit("tests/test_ffr.py requires Python 3.11+ (tomllib)")

EXE = sys.argv[1] if len(sys.argv) > 1 else "ffr.exe"
TMP = tempfile.mkdtemp(prefix="ff-test-")
RESULTS = []


def check(name, cond, detail=""):
    RESULTS.append((name, bool(cond), detail))
    print(("PASS " if cond else "FAIL ") + name + ((" :: " + str(detail)[:200]) if detail and not cond else ""))
    if not cond and os.environ.get("GITHUB_ACTIONS"):
        msg = (name + ((" :: " + str(detail)[:240]) if detail else "")).replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
        print("::error title=test failed::" + msg)


def run_cli(args, timeout=30, stdin=None):
    p = subprocess.run([EXE] + args, capture_output=True, timeout=timeout, input=stdin)
    return p.returncode, p.stdout, p.stderr


def check_index_outputs():
    """Neither the live build file nor a previous snapshot is part of the input."""
    import sqlite3
    from contextlib import closing
    from pathlib import Path

    for location in ("root", "nested", "outside"):
        base = Path(TMP) / ("index-" + location)
        root = base / "tree"
        (root / "keep").mkdir(parents=True)
        dest = root if location == "root" else base
        if location == "nested":
            # Enough siblings for the parallel directory scan on multi-core hosts.
            for i in range(32):
                (root / ("dir%d" % i)).mkdir()
            dest = root / "dir7"
        snapshot = dest / "index.sqlite"
        prior = base / "prior.sqlite"
        lookalike = (root if location == "outside" else dest) / "index.sqlite.1.2.building"
        other = root / "keep" / "index.sqlite"
        files = {other: b"keep", root / "other.sqlite": b"db", lookalike: b"x"}
        for path, data in files.items():
            path.write_bytes(data)
        for stage in ("first build", "rebuild"):
            if stage == "rebuild" and location == "nested":
                # A real change to a same-named input must still appear in diff.
                other.write_bytes(b"keep!")
                alternate = root / "DIR7" / "INDEX.SQLITE"
                if os.name == "nt" and alternate.exists():
                    snapshot = alternate
            expected = {path: path.stat().st_size for path in files}
            totals = (len(expected), sum(expected.values()))
            rc, out, err = run_cli(["index", root, "--db", snapshot, "--json"])
            label = "index %s %s excludes only its own output" % (location, stage)
            if rc != 0:
                check(label, False, (rc, err[:150]))
                break
            summary = json.loads(out)
            with closing(sqlite3.connect(snapshot)) as conn:
                rows = {Path(p): n for p, n in conn.execute("SELECT path, size FROM entries WHERE kind=0")}
                meta = dict(conn.execute("SELECT k, v FROM meta"))
            check(label, rows == expected and summary["errors"] == 0
                  and (summary["files"], summary["bytes"]) == totals
                  and (int(meta["files"]), int(meta["bytes"])) == totals,
                  (set(rows) ^ set(expected), totals, summary))
            if stage == "first build":
                shutil.copyfile(snapshot, prior)
                continue

            rc, out, err = run_cli(["diff", prior, snapshot, "--json"])
            diff = json.loads(out) if rc == 0 else {}
            changes = [(Path(r["path"]), r["change"], r["delta"]) for r in diff.get("items", [])]
            growth = 1 if location == "nested" else 0
            expected_changes = [(other, "grew", growth)] if growth else []
            check("index %s diff shows only input changes" % location,
                  rc == 0 and changes == expected_changes and diff["net_bytes"] == growth,
                  (rc, changes, diff.get("net_bytes"), err[:150]))


def run_cli_file(args, timeout=30):
    """stdout/stderr to files: for `job start`, whose background child inherits pipe handles."""
    out = os.path.join(TMP, "_out.txt")
    err = os.path.join(TMP, "_err.txt")
    with open(out, "wb") as fo, open(err, "wb") as fe:
        p = subprocess.run([EXE] + args, stdout=fo, stderr=fe, timeout=timeout)
    return p.returncode, open(out, "rb").read(), open(err, "rb").read()


class Mcp:
    def __init__(self, env=None):
        self.p = subprocess.Popen([EXE, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
        self.q = queue.Queue()
        self.rid = 0
        self.pending = []
        threading.Thread(target=self._rd, daemon=True).start()

    def _rd(self):
        for line in iter(self.p.stdout.readline, b""):
            self.q.put(line)

    def send_raw(self, data):
        self.p.stdin.write(data)
        self.p.stdin.flush()

    def send(self, obj):
        self.send_raw((json.dumps(obj) + "\n").encode())

    def expect_obj(self, timeout=10):
        try:
            line = self.q.get(timeout=timeout)
        except queue.Empty:
            raise TimeoutError("no response")
        return json.loads(line)

    def await_no_id(self, rid, timeout):
        """Wait up to timeout; return (True, None) if no response for id arrives."""
        dl = time.time() + timeout
        for i, r in enumerate(self.pending):
            if r.get("id") == rid:
                return False, self.pending.pop(i)
        while True:
            rem = dl - time.time()
            if rem <= 0:
                return True, None
            try:
                line = self.q.get(timeout=rem)
            except queue.Empty:
                return True, None
            try:
                r = json.loads(line)
            except Exception:
                continue
            if r.get("id") == rid:
                return False, r
            self.pending.append(r)

    def _await(self, rid, timeout):
        for i, r in enumerate(self.pending):
            if r.get("id") == rid:
                return self.pending.pop(i)
        dl = time.time() + timeout
        while time.time() < dl:
            try:
                line = self.q.get(timeout=max(0.05, dl - time.time()))
            except queue.Empty:
                break
            try:
                r = json.loads(line)
            except Exception:
                continue
            if r.get("id") == rid:
                return r
            self.pending.append(r)
        raise TimeoutError("no response id=%s" % rid)

    def init(self, ver):
        self.rid += 1
        self.send({"jsonrpc": "2.0", "id": self.rid, "method": "initialize",
                   "params": {"protocolVersion": ver, "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}})
        r = self._await(self.rid, 10)
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return r

    def req(self, method, params=None, timeout=10):
        self.rid += 1
        m = {"jsonrpc": "2.0", "id": self.rid, "method": method}
        if params is not None:
            m["params"] = params
        self.send(m)
        return self._await(self.rid, timeout)

    def tool(self, name, args, timeout=15):
        r = self.req("tools/call", {"name": name, "arguments": args}, timeout)
        res = r["result"]
        return res["content"][0]["text"], bool(res.get("isError"))

    def close(self):
        try:
            self.p.stdin.close()
        except Exception:
            pass
        try:
            self.p.kill()
        except Exception:
            pass
        try:
            self.p.wait(timeout=5)
        except Exception:
            pass



def start_hang_http():
    """TCP server that accepts a request then never responds.

    Returns (port, stop_event, client_gone_event); client_gone is set once the
    client closes the connection.
    """
    import socket

    hold = threading.Event()
    gone = threading.Event()
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen(5)
    port = srv.getsockname()[1]

    def run():
        c = None
        try:
            srv.settimeout(0.2)
            end = time.time() + 10.0
            while not hold.is_set() and time.time() < end and c is None:
                try:
                    c, _ = srv.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break
            if c is not None:
                try:
                    c.settimeout(0.5)
                    c.recv(4096)
                except Exception:
                    pass
                c.settimeout(0.1)
                dl = time.time() + 8.0
                while not hold.is_set() and time.time() < dl:
                    try:
                        d = c.recv(4096)
                        if d == b"":
                            gone.set()
                            break
                    except socket.timeout:
                        continue
                    except OSError:
                        gone.set()
                        break
        finally:
            try:
                if c is not None:
                    c.close()
            except Exception:
                pass
            try:
                srv.close()
            except Exception:
                pass

    threading.Thread(target=run, daemon=True).start()
    return port, hold, gone


def main():
    # Keep background update checks away from the real network / user state in tests.
    os.environ["FFR_NO_UPDATE_CHECK"] = "1"
    os.environ["FFR_UPDATE_STATE"] = os.path.join(TMP, "_update_state_default.json")
    os.environ.pop("FFR_UPDATE_BASE_URL", None)
    # ---------- basic ----------
    rc, out, err = run_cli(["--version"])
    check("version", rc == 0 and out.strip().startswith(b"ff 1."), out)

    # ---------- MCP: protocol negotiation ----------
    m = Mcp()
    r = m.init("9999-01-01")
    ver = r["result"].get("protocolVersion")
    check("mcp init unknown version not echoed", ver == "2025-03-26", ver)
    r = m.req("tools/list")
    tools = r["result"]["tools"]
    names = [t["name"] for t in tools]
    check("mcp tools count 37", len(tools) == 37, len(tools))
    check("mcp has restart", "restart" in names and "batch" in names and "write" in names and "update" in names)

    # write stdin=true must be rejected quickly, not hang the server
    t0 = time.time()
    try:
        text, is_err = m.tool("write", {"path": os.path.join(TMP, "w.txt"), "stdin": True}, timeout=5)
        check("mcp write stdin rejected", is_err and "not available over MCP" in text and not os.path.exists(os.path.join(TMP, "w.txt")), text)
    except TimeoutError:
        check("mcp write stdin rejected", False, "hung >5s")
    check("mcp server still responsive after reject", time.time() - t0 < 3)

    text, is_err = m.tool("run", {"cmd": ["cmd", "/c", "echo", "x"], "shell": "cmd", "stdin": "-"})
    check("mcp run stdin '-' rejected", is_err and "not available over MCP" in text, text[:120])

    # batch returns {"results": [...]}
    text, is_err = m.tool("batch", {"calls": [{"tool": "sysinfo", "args": {}}]})
    doc = json.loads(text)
    check("mcp batch shape {results:[...]}", (not is_err) and isinstance(doc, dict) and isinstance(doc.get("results"), list) and doc["results"][0]["tool"] == "sysinfo", text[:80])
    m.close()

    # init with a supported version echoes it
    m = Mcp()
    r = m.init("2025-03-26")
    check("mcp init supported version echoed", r["result"].get("protocolVersion") == "2025-03-26", r)
    m.close()

    # ---------- MCP: index exclude string is one glob, not chars ----------
    # (exclude prunes DIRECTORIES only: README "剪枝"; use subdirs to test)
    d = os.path.join(TMP, "idx")
    os.makedirs(os.path.join(d, "subdir"), exist_ok=True)
    os.makedirs(os.path.join(d, "keepdir"), exist_ok=True)
    open(os.path.join(d, "subdir", "x.txt"), "w").write("x")
    open(os.path.join(d, "keepdir", "y.txt"), "w").write("y")
    db = os.path.join(TMP, "idx.sqlite")
    m = Mcp()
    m.init("2025-03-26")
    text, is_err = m.tool("index", {"path": d, "db": db, "exclude": "sub*"})
    m.close()
    rc, out, _ = run_cli(["query", db, "SELECT path FROM entries ORDER BY path"])
    paths = out.decode("utf-8", "replace")
    check("index exclude string is a glob", (not is_err) and ("subdir" not in paths) and ("keepdir" in paths), (text[:80], paths[:200]))
    rc, out, err = run_cli(["find", d, "--name", "[kK]*"])
    check("find name char-class glob works", rc == 0 and b"keepdir" in out and b"subdir" not in out, (rc, out[:160], err[:80]))
    check_index_outputs()

    # ---------- numeric validation: no crash ----------
    rc, out, err = run_cli(["watch", TMP, "--seconds", "1e308"])
    check("watch --seconds 1e308 -> ordinary error", rc == 1 and b"seconds" in err, (rc, err[:120]))
    rc, out, err = run_cli(["watch", TMP, "--seconds", "-5"])
    check("watch --seconds -5 -> error", rc == 1, rc)
    rc, out, err = run_cli(["du", TMP, "--budget", "1e308"])
    check("du --budget 1e308 -> ordinary error", rc == 1 and b"budget" in err, (rc, err[:120]))
    rc, out, err = run_cli(["report", TMP, "--budget", "-1"])
    check("report --budget -1 -> error", rc == 1, rc)
    rc, out, err = run_cli(["du", TMP, "--budget", "0.001", "--json", "--state", os.path.join(TMP, "du.state")])
    check("du --budget tiny still works", rc == 0 and out.startswith(b"{"), (rc, err[:120]))

    # ---------- checkpoint --state cannot overwrite/delete arbitrary files ----------
    victim = os.path.join(TMP, "state-victim.txt")
    open(victim, "w").write("KEEP")
    rc, out, err = run_cli(["find", TMP, "--state", victim])
    check("find --state refuses non-state file", rc != 0 and b"refusing" in err and open(victim).read() == "KEEP" and os.path.exists(victim), (rc, err[:160]))
    rc, out, err = run_cli(["du", TMP, "--state", victim])
    check("du --state refuses non-state file", rc != 0 and open(victim).read() == "KEEP", (rc, err[:120]))
    pdir = os.path.join(TMP, "pausedir")
    for i in range(250):
        os.makedirs(os.path.join(pdir, "d%03d" % i), exist_ok=True)
    pstate = os.path.join(TMP, "pause.state")
    rc, out, err = run_cli(["du", pdir, "--budget", "0.00001", "--state", pstate, "--json"])
    paused_ok = rc == 0 and os.path.exists(pstate) and b'"status": "paused"' in out
    raw_state = open(pstate, encoding="utf-8").read() if os.path.exists(pstate) else ""
    check("state file tagged as ff state", paused_ok and '"ff_state"' in raw_state, (rc, os.path.exists(pstate), raw_state[:160], err[:120]))
    rc2, out2, err2 = run_cli(["du", pdir, "--state", pstate, "--json"])
    check("paused state resumes and clears", rc2 == 0 and b'"status": "complete"' in out2 and not os.path.exists(pstate), (rc2, os.path.exists(pstate), err2[:120]))

    # ---------- write patch: binary safe ----------
    f = os.path.join(TMP, "bin.dat")
    open(f, "wb").write(bytes([0xFF, 0xFE, 0x41, 0x20, 0x42]))
    rc, out, err = run_cli(["write", f, "--old", "A", "--new", "Z"])
    data = open(f, "rb").read()
    check("write patch binary-safe", rc == 0 and data == bytes([0xFF, 0xFE, 0x5A, 0x20, 0x42]), (rc, data.hex()))
    ft = os.path.join(TMP, "t.txt")
    open(ft, "w").write("hello world world")
    rc, out, err = run_cli(["write", ft, "--old", "world", "--new", "ff"])
    check("write patch text first-only", rc == 0 and open(ft).read() == "hello ff world", open(ft).read())
    rc, out, err = run_cli(["write", ft, "--old", "ff", "--new", "WW", "--all"])
    check("write patch --all", rc == 0 and open(ft).read() == "hello WW world", open(ft).read())
    before = open(ft).read()
    rc, out, err = run_cli(["write", ft, "--old", "WW"])
    check("write patch missing --new is an error (no silent delete)", rc != 0 and b"requires --new" in err and open(ft).read() == before, (rc, err[:140], open(ft).read()))
    check("atomic write leaves no temp files", not any(".fftmp" in n for n in os.listdir(TMP)), [n for n in os.listdir(TMP) if ".fftmp" in n])

    # ---------- read long-line bound / negative selector / device paths ----------
    huge_line = os.path.join(TMP, "huge-line.txt")
    with open(huge_line, "wb") as f:
        f.write(b"x" * (8 * 1024 * 1024 + 1) + b"\rsecond\r")
    rc, out, err = run_cli(["read", huge_line, "--tail", "100000"], timeout=20)
    check("read --tail recognizes CR lines spanning the 8 MiB window",
          rc == 0 and out == b"x" * (4 * 1024 * 1024) + b" ...[line truncated]\nsecond\n",
          (rc, len(out), out[-40:]))
    with open(huge_line, "wb") as f:
        f.write(b"a" * (5 * 1024 * 1024) + b"\nsecond\n")
    rc, out, err = run_cli(["read", huge_line, "--head", "1"], timeout=20)
    check("read bounds an over-long line", rc == 0 and b"line truncated" in out and len(out) <= 4 * 1024 * 1024 + 200, (rc, len(out), err[:100]))
    rc, out, err = run_cli(["read", huge_line, "--tail", "1"], timeout=20)
    check("read --tail large file is bounded and exact", rc == 0 and out == b"second\n", (rc, len(out), out[-40:]))
    rc, out, err = run_cli(["read", huge_line, "--tail", "2"], timeout=20)
    check("read --tail caps an over-long line and keeps the next line",
          rc == 0 and out == b"a" * (4 * 1024 * 1024) + b" ...[line truncated]\nsecond\n",
          (rc, len(out), out[-40:]))
    with open(huge_line, "ab") as f:
        f.write(b"\r\n")
    rc, out, err = run_cli(["read", huge_line, "--tail", "1", "--number"], timeout=20)
    check("read --tail preserves a final blank line", rc == 0 and out == b"-\t\n", (rc, out[-40:]))
    rc, out, err = run_cli(["read", ft, "--head", "-1"])
    check("read rejects negative counts", rc != 0 and b"must be >= 0" in err, (rc, err[:120]))
    for tool, args in [("read", ["read", r"\\.\pipe\ffr-nope"]),
                       ("ls", ["ls", r"\\.\pipe\ffr-nope"]),
                       ("grep", ["grep", "x", r"\\.\pipe\ffr-nope"])]:
        t0 = time.time()
        rc, out, err = run_cli(args, timeout=8)
        check("device/pipe path rejected by " + tool, rc == 1 and b"device/pipe path" in err and time.time() - t0 < 3, (rc, err[:120]))
    for badp in (r"\\./pipe\ffr-nope", "//?/pipe/ffr-nope", r"\\localhost\pipe\ffr-nope"):
        rc_r, _, err_r = run_cli(["read", badp], timeout=8)
        rc_w, _, err_w = run_cli(["write", badp, "--text", "x"], timeout=8)
        rc_s, _, err_s = run_cli(["run", "--stdin-file", badp, "--", "cmd", "/c", "echo", "x"], timeout=8)
        check("mixed/UNC pipe path rejected: " + badp,
              rc_r == 1 and b"device/pipe path" in err_r
              and rc_w == 1 and b"device/pipe path" in err_w
              and rc_s == 1 and b"device/pipe path" in err_s,
              ((rc_r, err_r[:60]), (rc_w, err_w[:60]), (rc_s, err_s[:60])))
    # ls multi-batch directory (> 8 KiB NtQueryDirectoryFile buffer)
    many_dir = os.path.join(TMP, "ls-many")
    os.makedirs(many_dir, exist_ok=True)
    want_names = {"long_entry_name_%04d.txt" % i for i in range(300)}
    for nm in want_names:
        open(os.path.join(many_dir, nm), "wb").write(b"x")
    rc, out, err = run_cli(["ls", many_dir], timeout=15)
    got_lines = out.decode("utf-8", "replace").splitlines()
    check("ls multi-batch NtQueryDirectoryFile exact without duplicates",
          rc == 0 and len(got_lines) == len(want_names) and set(got_lines) == want_names,
          (rc, len(got_lines), len(set(got_lines)), err[:120]))
    # ls path forms: the native directory lister needs a canonical absolute
    # backslash path; relative / forward-slash / dot forms must be normalised
    rc_abs, out_abs, _ = run_cli(["ls", TMP, "--long"])
    fwd = TMP.replace("\\", "/")
    rc, out, err = run_cli(["ls", fwd + "/", "--long"])
    check("ls accepts forward-slash paths", rc == 0 and out == out_abs, (rc, out[:120], err[:120]))
    p = subprocess.run([EXE, "ls", ".", "--long"], cwd=TMP, capture_output=True, timeout=10)
    check("ls accepts . (cwd) paths", p.returncode == 0 and p.stdout == out_abs, (p.returncode, p.stdout[:120]))
    p = subprocess.run([EXE, "ls", "sub\\..\\" + os.path.basename(TMP), "--long"], cwd=os.path.dirname(TMP), capture_output=True, timeout=10)
    rc, out, err = run_cli(["ls", TMP + "\\.", "--long"])
    check("ls accepts dot components in paths", p.returncode == 0 and p.stdout == out_abs and rc == 0 and out == out_abs, (p.returncode, rc, err[:120]))

    # ---------- mv: no silent overwrite; --force ----------
    s = os.path.join(TMP, "src.txt")
    t = os.path.join(TMP, "dst.txt")
    open(s, "w").write("SOURCE")
    open(t, "w").write("DEST")
    rc, out, err = run_cli(["mv", s, t])
    check("mv refuses existing dst", rc != 0 and b"destination exists" in err and open(s).read() == "SOURCE" and open(t).read() == "DEST", (rc, err[:100]))
    rc, out, err = run_cli(["mv", s, t, "--force"])
    check("mv --force overwrites", rc == 0 and open(t).read() == "SOURCE" and not os.path.exists(s), (rc, err[:120]))

    # ---------- cp: refuse copying dir into itself ----------
    a = os.path.join(TMP, "a")
    os.makedirs(os.path.join(a, "inner"), exist_ok=True)
    open(os.path.join(a, "inner", "f.txt"), "w").write("1")
    rc, out, err = run_cli(["cp", "-r", a, os.path.join(a, "sub")])
    check("cp refuses dst inside src", rc != 0 and b"into itself" in err and not os.path.exists(os.path.join(a, "sub")), (rc, err[:120]))
    ok2 = os.path.join(TMP, "acopy")
    rc, out, err = run_cli(["cp", "-r", a, ok2])
    check("cp -r normal still works", rc == 0 and os.path.exists(os.path.join(ok2, "inner", "f.txt")), (rc, err[:120]))

    # ---------- jobs: creation-time guard + streaming logs ----------
    rc, out, err = run_cli_file(["job", "start", "--", "python", "-c", "import time; time.sleep(30)"])
    jid = out.decode("utf-8", "replace").split()[1] if rc == 0 else ""
    time.sleep(0.4)
    rc, out, err = run_cli(["job", "list", "--json"])
    jobs = json.loads(out) if rc == 0 and out.strip() else []
    j = [x for x in jobs if x.get("id") == jid]
    check("job start/list alive", bool(j) and j[0].get("alive") is True and j[0].get("created", 0) > 0, (jid, out[:200]))
    if j:
        # tamper creation time -> must be treated as dead; stop must NOT kill the live pid
        mf = os.path.join(tempfile.gettempdir(), "ffjobs", jid, "meta.json")
        mt = json.load(open(mf, encoding="utf-8"))
        pid = mt["pid"]
        mt["created"] = mt["created"] + 1
        open(mf, "w", encoding="utf-8").write(json.dumps(mt))
        rc, out, err = run_cli(["job", "list", "--json"])
        jobs2 = json.loads(out)
        alive2 = [x for x in jobs2 if x.get("id") == jid][0].get("alive")
        check("job stale-created reported not alive", alive2 is False, alive2)
        rc, out, err = run_cli(["job", "stop", jid])
        check("job stop skips reused pid", b"not running" in out, out[:80])
        tl = subprocess.run(["tasklist", "/FI", "PID eq %d" % pid], capture_output=True).stdout
        check("job tampered pid untouched", str(pid).encode() in tl, pid)
        subprocess.run(["taskkill", "/PID", str(pid), "/F"], capture_output=True)
    # normal stop works
    rc, out, err = run_cli_file(["job", "start", "--", "python", "-c", "import time; time.sleep(30)"])
    jid2 = out.decode("utf-8", "replace").split()[1] if rc == 0 else ""
    time.sleep(0.4)
    rc, out, err = run_cli(["job", "stop", jid2])
    check("job stop kills own job", b"killed" in out, out[:80])

    rc, out, err = run_cli_file(["job", "start", "--", "python", "-c", "print('L1');print('L2');print('L3')"])
    jid3 = out.decode("utf-8", "replace").split()[1] if rc == 0 else ""
    time.sleep(0.8)
    rc, out, err = run_cli(["job", "logs", jid3, "--tail", "2"])
    check("job logs --tail 2", rc == 0 and out == b"L2\nL3\n", out[:80])
    rc, out, err = run_cli(["job", "logs", jid3])
    check("job logs full stream", rc == 0 and out.replace(b"\r\n", b"\n") == b"L1\nL2\nL3\n", out[:80])

    rc, out, err = run_cli(["job", "logs", r"..\x"])
    check("job logs rejects traversal id", rc != 0 and b"invalid job id" in err, (rc, err[:120]))
    rc, out, err = run_cli(["job", "stop", r"C:\Windows"])
    check("job stop rejects absolute path id", rc != 0 and b"invalid job id" in err, (rc, err[:120]))
    rc, out, err = run_cli(["schedule", "del", r"..\x"])
    check("schedule del rejects traversal name", rc != 0 and b"invalid task name" in err, (rc, err[:120]))
    rc, out, err = run_cli(["schedule", "add", r"a\..\b", "--at", "12:00", "--cmd", "echo x"])
    check("schedule add rejects traversal name", rc != 0 and b"invalid task name" in err, (rc, err[:120]))

    # ---------- job stop kills descendants too (not just the direct child) ----------
    def _job_proc_running(img):
        tl = subprocess.run(["tasklist", "/FI", "IMAGENAME eq " + img, "/NH"], capture_output=True, text=True).stdout
        return img.lower() in tl.lower()
    child_exe = os.path.join(TMP, "ffrjobchild.exe")
    shutil.copyfile(r"C:\Windows\System32\ping.exe", child_exe)
    child_pidf = os.path.join(TMP, "jobchild.pid")
    if os.path.exists(child_pidf):
        os.remove(child_pidf)
    parent_py = os.path.join(TMP, "job_parent.py")
    open(parent_py, "w", encoding="utf-8").write(
        "import subprocess, sys, time\n"
        "p = subprocess.Popen([sys.argv[1], '-n', '40', '127.0.0.1'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n"
        "open(sys.argv[2], 'w').write(str(p.pid))\n"
        "time.sleep(60)\n")
    rc, out, err = run_cli_file(["job", "start", "--", sys.executable, parent_py, child_exe, child_pidf])
    jid4 = out.decode("utf-8", "replace").split()[1] if rc == 0 and out.split() else ""
    for _ in range(30):
        if os.path.exists(child_pidf):
            break
        time.sleep(0.1)
    time.sleep(0.3)
    child_was = _job_proc_running("ffrjobchild.exe")
    rc, out, err = run_cli(["job", "stop", jid4])
    time.sleep(0.5)
    child_left = _job_proc_running("ffrjobchild.exe")
    if child_left:
        subprocess.run(["taskkill", "/IM", "ffrjobchild.exe", "/F"], capture_output=True)
    check("job stop kills descendant tree", child_was and not child_left and b"killed" in out, (child_was, child_left, out[:80], err[:80]))

    # ---------- MCP hardening: request/result caps, async call, cancel ----------
    m = Mcp()
    m.init("2025-03-26")
    m.send_raw(b"{" + b" " * (2 * 1024 * 1024) + b"}\n")
    try:
        r = m._await(None, 5)
    except TimeoutError:
        r = {}
    err_obj = r.get("error", {}) if isinstance(r, dict) else {}
    alive_big = m.req("ping", timeout=5) is not None
    check("mcp oversized request line rejected, server alive", err_obj.get("code") == -32600 and "too large" in str(err_obj.get("message", "")) and alive_big, r)

    m.send_raw((json.dumps([{"jsonrpc": "2.0", "id": 99001, "method": "tools/call", "params": {"name": "ls", "arguments": {"path": TMP}}}]) + "\n").encode())
    try:
        br = m.expect_obj(5)
    except TimeoutError:
        br = None
    check("mcp batch array rejects tools/call", isinstance(br, list) and len(br) == 1 and br[0].get("error", {}).get("code") == -32600, br)

    text, is_err = m.tool("batch", {"calls": [{"tool": "stat", "args": {"path": TMP}}] * 33}, timeout=10)
    check("mcp batch call count capped", is_err and "too many calls" in text, text[:120])

    capf = os.path.join(TMP, "cap-read.txt")
    with open(capf, "wb") as f:
        f.write((b"abcdefghij" * 1024) * 320)  # ~3.2 MiB
    text, is_err = m.tool("read", {"path": capf, "all": True}, timeout=20)
    check("mcp result bytes capped with truncation marker", (not is_err) and "output truncated" in text and len(text) <= 2 * 1024 * 1024 + 300, (is_err, len(text), text[-120:]))
    text, is_err = m.tool("batch", {"calls": [{"tool": "read", "args": {"path": capf}}] * 3}, timeout=30)
    bdoc = {}
    try:
        bdoc = json.loads(text)
    except Exception:
        pass
    bitems = bdoc.get("results", []) if isinstance(bdoc, dict) else []
    check("mcp batch truncation stays valid JSON with truncated flags",
          len(text) <= 2 * 1024 * 1024 and bdoc.get("truncated") is True
          and len(bitems) == 3 and all(r.get("truncated") is True and isinstance(r.get("text"), str) for r in bitems),
          (len(text), [r.get("truncated") for r in bitems], text[-100:]))
    rc, out, err = run_cli(["call", "batch", json.dumps({"calls": [{"tool": "read", "args": {"path": capf}}] * 3})], timeout=30)
    cdoc = {}
    try:
        cdoc = json.loads(out.decode("utf-8", "replace"))
    except Exception:
        pass
    check("ffr call batch truncation stays valid JSON",
          rc == 0 and len(out) <= 2 * 1024 * 1024 + 1 and cdoc.get("truncated") is True
          and len(cdoc.get("results", [])) == 3 and all(r.get("truncated") is True for r in cdoc.get("results", [])),
          (rc, len(out), out[-120:], err[:100]))
    evil_calls = [{"tool": "read", "args": {"path": capf}}] + [{"tool": "\x00" * 128, "args": {}} for _ in range(31)]
    etext, eerr_flag = m.tool("batch", {"calls": evil_calls}, timeout=30)
    edoc = {}
    try:
        edoc = json.loads(etext)
    except Exception:
        pass
    eres = edoc.get("results", []) if isinstance(edoc, dict) else []
    check("mcp batch escaped tool names stay within JSON limit",
          len(etext.encode("utf-8")) <= 2 * 1024 * 1024 and isinstance(edoc, dict)
          and len(eres) == 32 and all("\x00" not in str(r.get("tool", "")) for r in eres)
          and edoc.get("truncated") is True,
          (len(etext.encode("utf-8")), len(eres), [r.get("tool", "")[:20] for r in eres[:2]]))

    m.rid += 1
    wid = m.rid
    m.send({"jsonrpc": "2.0", "id": wid, "method": "tools/call", "params": {"name": "watch", "arguments": {"path": TMP, "seconds": 30}}})
    t0 = time.time()
    pr = m.req("ping", timeout=3)
    ping_el = time.time() - t0
    responsive = ping_el < 2.0 and pr is not None
    m.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": wid, "reason": "test"}})
    quiet, wresp = m.await_no_id(wid, 1.5)
    alive_w = m.req("ping", timeout=3) is not None
    check("mcp watch runs async (ping answered while watching)", responsive, round(ping_el, 2))
    check("mcp cancel suppresses watch result, server alive", quiet and alive_w, wresp)

    cancel_exe = os.path.join(TMP, "ffrcancel.exe")
    shutil.copyfile(r"C:\Windows\System32\ping.exe", cancel_exe)
    def _cancel_running(img):
        tl = subprocess.run(["tasklist", "/FI", "IMAGENAME eq " + img, "/NH"], capture_output=True, text=True).stdout
        return img.lower() in tl.lower()
    m.rid += 1
    rid2 = m.rid
    m.send({"jsonrpc": "2.0", "id": rid2, "method": "tools/call", "params": {"name": "run", "arguments": {"cmd": [cancel_exe, "-n", "30", "127.0.0.1"], "shell": "none"}}})
    time.sleep(0.5)
    run_before = _cancel_running("ffrcancel.exe")
    m.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": rid2}})
    quiet2, rresp = m.await_no_id(rid2, 2.0)
    alive_r = m.req("ping", timeout=3) is not None
    time.sleep(0.2)
    run_after = _cancel_running("ffrcancel.exe")
    if run_after:
        subprocess.run(["taskkill", "/IM", "ffrcancel.exe", "/F"], capture_output=True)
    check("mcp cancel kills running run child and suppresses result",
          run_before and quiet2 and (not run_after) and alive_r,
          (run_before, quiet2, run_after, alive_r, rresp))

    import http.server
    class _H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            body = b"FETCH-STREAM-OK" if self.path == "/small" else b"X" * (3 * 1024 * 1024)
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except Exception:
                pass
        def log_message(self, *a):
            pass
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    port = srv.server_address[1]
    try:
        text, is_err = m.tool("fetch", {"url": "http://127.0.0.1:%d/small" % port}, timeout=20)
        check("fetch streams response body", (not is_err) and text.strip() == "FETCH-STREAM-OK", (is_err, text[:100]))
        text, is_err = m.tool("fetch", {"url": "http://127.0.0.1:%d/big" % port}, timeout=30)
        check("fetch big body capped by MCP result limit", (not is_err) and "output truncated" in text and len(text) <= 2 * 1024 * 1024 + 300, (is_err, len(text), text[-100:]))
    finally:
        srv.shutdown()
        srv.server_close()
    m.close()

    # ---------- fetch hardening ----------
    m = Mcp()
    m.init("2025-03-26")
    text, is_err = m.tool("fetch", {"url": "file:///C:/Windows/win.ini"})
    check("fetch rejects non-http scheme", is_err and "http" in text.lower(), text[:120])
    text, is_err = m.tool("fetch", {"url": "-o/tmp/x"})
    check("fetch rejects option-looking url", is_err, text[:120])
    text, is_err = m.tool("fetch", {"url": "http://127.0.0.1:1/", "header": ["@C:/Windows/win.ini"]})
    check("fetch rejects @file header", is_err and "@" in text, text[:120])
    text, is_err = m.tool("fetch", {"url": "http://127.0.0.1:1/", "timeout": -1})
    check("fetch rejects negative timeout", is_err and "timeout" in text.lower(), text[:120])
    text, is_err = m.tool("fetch", {"url": "http://127.0.0.1:1/", "timeout": 1e308})
    check("fetch rejects huge timeout", is_err and "timeout" in text.lower(), text[:120])
    text, is_err = m.tool("fetch", {"url": "http://127.0.0.1:1/", "out": r"\\.\pipe\ffr-nope"})
    check("fetch rejects device/pipe out path", is_err and "device/pipe path" in text, text[:120])
    m.close()

    # ---------- fetch ignores user curlrc (-q) ----------
    curl_home = os.path.join(TMP, "curlhome")
    os.makedirs(curl_home, exist_ok=True)
    for nm in (".curlrc", "_curlrc"):
        open(os.path.join(curl_home, nm), "w", encoding="utf-8").write('header = "X-Curlrc-Leak: yes"\n')
    seen_hdr = {}
    class _HC(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            seen_hdr.update(dict(self.headers))
            body = b"CURLRC-OK"
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        def log_message(self, *a):
            pass
    csrv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _HC)
    threading.Thread(target=csrv.serve_forever, daemon=True).start()
    try:
        cenv = dict(os.environ)
        cenv.update({"USERPROFILE": curl_home, "HOME": curl_home, "CURL_HOME": curl_home})
        cp = subprocess.run([EXE, "fetch", "http://127.0.0.1:%d/" % csrv.server_address[1]],
                            capture_output=True, timeout=20, env=cenv)
        check("fetch ignores user curlrc",
              cp.returncode == 0 and b"CURLRC-OK" in cp.stdout and "X-Curlrc-Leak" not in seen_hdr,
              (cp.returncode, cp.stdout[:80], seen_hdr.get("X-Curlrc-Leak")))
    finally:
        csrv.shutdown()
        csrv.server_close()

    # ---------- run timeout kills the tree ----------
    t0 = time.time()
    rc, out, err = run_cli(["run", "--shell", "cmd", "--timeout", "0.6", "ping -n 20 127.0.0.1"], timeout=15)
    el = time.time() - t0
    check("run timeout kills tree fast", rc == 124 and el < 4.0, (rc, round(el, 2)))

    # ---------- run max_bytes validation + elevated helper direct argv (no cmd.exe parse) ----------
    rc, out, err = run_cli(["run", "--max-bytes", "0", "--", "cmd", "/c", "echo", "x"])
    check("run --max-bytes 0 rejected", rc == 1 and b"max-bytes" in err, (rc, err[:120]))
    rc, out, err = run_cli(["eventlog", "--max", "0"])
    check("eventlog --max 0 rejected", rc == 1 and b"max" in err, (rc, err[:120]))
    rc, out, err = run_cli(["eventlog", "--max", "1000000"])
    check("eventlog --max huge rejected", rc == 1 and b"max" in err, (rc, err[:120]))
    arb = os.path.join(TMP, "arbitrary.txt")
    open(arb, "w").write("IMPORTANT")
    rc, out, err = run_cli(["index", os.path.join(TMP, "idx"), "--db", arb])
    check("index refuses overwriting a non-index file", rc != 0 and open(arb).read() == "IMPORTANT" and b"refusing" in err, (rc, err[:140]))

    elev_payload = os.path.join(TMP, "elev_payload.py")
    open(elev_payload, "w", encoding="utf-8").write(
        "import os, sys\n"
        "print(repr(sys.argv[1:]))\n"
        "print(os.environ.get('FOO', ''))\n"
        "print(os.getcwd())\n"
        "sys.exit(7)\n")
    elev_dir = os.path.join(TMP, "elev_test")
    os.makedirs(elev_dir, exist_ok=True)
    elev_out = os.path.join(elev_dir, "elev_out.txt")
    elev_err = os.path.join(elev_dir, "elev_err.txt")
    elev_cfg = os.path.join(elev_dir, "elev_cfg.json")
    cfg_bytes = json.dumps({
        "shell": "none",
        "toks": [sys.executable, elev_payload, "a&b", "%PATH%", '"q"', "x y"],
        "cwd": TMP,
        "env": ["FOO=bar&baz"],
        "stdin_path": None,
        "stdout_path": elev_out,
        "stderr_path": elev_err,
    }).encode("utf-8")
    open(elev_cfg, "wb").write(cfg_bytes)
    cfg_sha = hashlib.sha256(cfg_bytes).hexdigest()
    rc, out, err = run_cli(["__elevrun", elev_cfg, "--sha256", cfg_sha])
    eo = open(elev_out, encoding="utf-8").read() if os.path.exists(elev_out) else ""
    check("elevated helper passes argv/env/cwd directly (no cmd parsing)",
          rc == 7 and "a&b" in eo and "%PATH%" in eo and "bar&baz" in eo and "x y" in eo and os.path.normcase(TMP) in os.path.normcase(eo),
          (rc, eo[:220], err[:120]))
    rc_nosha, _, _ = run_cli(["__elevrun", elev_cfg])
    check("elevated helper requires --sha256", rc_nosha == 2, rc_nosha)
    rc_badsha, _, _ = run_cli(["__elevrun", elev_cfg, "--sha256", "0" * 64])
    check("elevated helper rejects mismatched --sha256", rc_badsha == 2, rc_badsha)
    outside_out = os.path.join(TMP, "elev_outside.txt")
    esc_bytes = json.dumps({
        "shell": "none",
        "toks": [sys.executable, "-c", "print('bad')"],
        "cwd": TMP,
        "env": [],
        "stdin_path": None,
        "stdout_path": outside_out,
        "stderr_path": elev_err,
    }).encode("utf-8")
    esc_cfg = os.path.join(elev_dir, "elev_esc.json")
    open(esc_cfg, "wb").write(esc_bytes)
    rc_esc, _, _ = run_cli(["__elevrun", esc_cfg, "--sha256", hashlib.sha256(esc_bytes).hexdigest()])
    check("elevated helper rejects output path outside cfg dir",
          rc_esc != 0 and not os.path.exists(outside_out), (rc_esc, os.path.exists(outside_out)))
    to_bytes = json.dumps({
        "shell": "none",
        "toks": [sys.executable, "-c", "import time; time.sleep(20)"],
        "cwd": TMP,
        "env": [],
        "timeout": 0.5,
        "stdin_path": None,
        "stdout_path": elev_out,
        "stderr_path": elev_err,
    }).encode("utf-8")
    to_cfg = os.path.join(elev_dir, "elev_to.json")
    open(to_cfg, "wb").write(to_bytes)
    t0_elev = time.time()
    rc_to, _, _ = run_cli(["__elevrun", to_cfg, "--sha256", hashlib.sha256(to_bytes).hexdigest()], timeout=10)
    check("elevated helper enforces timeout", rc_to == 124 and time.time() - t0_elev < 5.0, (rc_to, round(time.time() - t0_elev, 2)))

    # timeout also bounds descendants that inherit stdout/stderr after the direct child exits
    t0 = time.time()
    rc, out, err = run_cli(["run", "--shell", "cmd", "--timeout", "0.8", "--json", "cmd /c start /b ping -n 6 127.0.0.1"], timeout=15)
    el = time.time() - t0
    jd = {}
    try:
        jd = json.loads(out.decode("utf-8", "replace"))
    except Exception:
        pass
    check("run timeout bounds inherited-pipe descendant", rc == 124 and el < 3.0 and jd.get("timed_out") is True, (rc, round(el, 2), out[:120]))

    # ---------- grep: parallel prefix boundary + empty pattern ----------
    # required-prefix regex prefilters scan large files in <=4 parallel chunks
    bf = os.path.join(TMP, "grep-boundary.txt")
    n = 8 * 1024 * 1024
    buf = bytearray(b"A" * n)
    for B in (n // 4, n // 3, n // 2, (2 * n) // 3, (3 * n) // 4):
        start = B - 4  # "ZZZneeded" (9 bytes) straddles B
        buf[start - 1] = 10
        buf[start:start + 9] = b"ZZZneeded"
        buf[start + 9] = ord("1")
        buf[start + 10] = 10
    open(bf, "wb").write(buf)
    rc, out, err = run_cli(["grep", "ZZZneeded[0-9]+", bf], timeout=30)
    hits = out.splitlines()
    check("grep parallel boundary keeps straddling matches", rc == 0 and len(hits) == 5 and all(h.endswith(b":ZZZneeded1") for h in hits), (rc, len(hits), err[:120]))

    # big (>32 MiB) binary + regex: whole-file scan catches matches spanning chunk edges
    bb = os.path.join(TMP, "grep-big-binary.bin")
    with open(bb, "wb") as f:
        f.write(b"\x00" * (33 * 1024 * 1024))
        f.seek(4 * 1024 * 1024 - 2600)
        f.write(b"A" * 3000)
    rc, out, err = run_cli(["grep", "A{3000}", bb, "--binary"], timeout=60)
    check("grep big binary regex finds cross-chunk match", rc == 0 and b":4191704:" in out, (rc, out[:120], err[:120]))
    rc, out, err = run_cli(["grep", "A{3000}", bb, "--binary", "--max-file-size", "0"], timeout=30)
    check("grep unlimited binary regex rejected", rc == 1 and b"max_file_size_mb=0" in err, (rc, err[:160]))
    rc, out, err = run_cli(["grep", "a" * 3000, bb, "--binary", "-i"], timeout=60)
    check("grep big binary literal ignore-case works", rc == 0 and b":4191704:" in out, (rc, out[:120], err[:120]))
    m = Mcp()
    m.init("2025-03-26")
    text, is_err = m.tool("grep", {"pattern": "A{3000}", "path": bb, "binary": True, "max_file_size_mb": 0}, timeout=10)
    alive = m.req("ping", timeout=5) is not None
    m.close()
    check("mcp grep unlimited binary regex rejected, server alive", is_err and "max_file_size_mb=0" in text and alive, (is_err, text[:160]))
    rc1, _, err1 = run_cli(["grep", "A{3000}", bb, "--binary", "--max-file-size", "1e308"], timeout=15)
    rc2, _, err2 = run_cli(["grep", "A{3000}", bb, "--binary", "--max-file-size", "inf"], timeout=15)
    check("grep max-file-size huge/non-finite rejected",
          rc1 == 1 and rc2 == 1 and b"256" in err1 and b"256" in err2,
          (rc1, err1[:120], rc2, err2[:120]))
    m = Mcp()
    m.init("2025-03-26")
    text, is_err = m.tool("grep", {"pattern": "A{3000}", "path": bb, "binary": True, "max_file_size_mb": 1e308}, timeout=10)
    alive2 = m.req("ping", timeout=5) is not None
    m.close()
    check("mcp grep huge max_file_size_mb rejected, server alive",
          is_err and "256" in text and alive2, (is_err, text[:160]))

    ep = os.path.join(TMP, "empty-pat.txt")
    open(ep, "wb").write(b"abc\n")
    rc, out, err = run_cli(["grep", "", ep, "--ignore-case"], timeout=10)
    check("grep empty pattern rejected cleanly", rc == 1 and b"empty pattern" in err, (rc, err[:100]))
    m = Mcp()
    m.init("2025-03-26")
    text, is_err = m.tool("grep", {"pattern": "", "path": ep, "ignore_case": True}, timeout=5)
    check("mcp grep empty pattern rejected", is_err and "empty pattern" in text, text[:120])
    text, is_err = m.tool("ls", {"path": TMP}, timeout=5)
    check("mcp server alive after empty-pattern grep", not is_err, text[:80])
    m.close()

    # ---------- grep: -i literal parallel scan + multi-file pool ----------
    ci = os.path.join(TMP, "grep-ci-boundary.txt")
    n = 8 * 1024 * 1024
    buf = bytearray(b"a" * n)
    chunk = (n + 3) // 4
    for B in (chunk, 2 * chunk, 3 * chunk):
        start = B - 4  # "NeEdle_CI" (9 bytes) straddles the chunk boundary
        buf[start - 1] = 10
        buf[start:start + 9] = b"NeEdle_CI"
        buf[start + 9] = 10
    open(ci, "wb").write(buf)
    rc, out, err = run_cli(["grep", "-i", "needle_ci", ci], timeout=30)
    hits = out.splitlines()
    check("grep -i literal parallel boundary keeps straddling matches",
          rc == 0 and len(hits) == 3 and all(h.endswith(b"NeEdle_CI") for h in hits),
          (rc, len(hits), err[:120]))
    ci2 = os.path.join(TMP, "grep-ci.txt")
    open(ci2, "wb").write(b"HeLLo world\nnope\nhello again\n")
    rc, out, err = run_cli(["grep", "hello", ci2, "-i"])
    lines = out.splitlines()
    check("grep -i literal matches mixed case",
          rc == 0 and len(lines) == 2 and lines[0].endswith(b":1:HeLLo world") and lines[1].endswith(b":3:hello again"),
          (rc, out[:160]))
    gdir = os.path.join(TMP, "grep-many")
    os.makedirs(gdir)
    for i in range(80):
        with open(os.path.join(gdir, "g%02d.txt" % i), "wb") as f:
            f.write(b"hit HITX line\n" if i % 8 == 0 else b"plain line\n")
    rc, out, err = run_cli(["grep", "HITX", gdir, "--files-only"], timeout=30)
    files = out.splitlines()
    check("grep --files-only over many files lists each hit once",
          rc == 0 and len(files) == 10 and len(set(files)) == 10 and all(f.endswith(b".txt") for f in files),
          (rc, len(files), err[:120]))
    rc, out, err = run_cli(["grep", "HITX", gdir, "--max", "3"], timeout=30)
    check("grep --max over many files returns exactly max rows",
          rc == 0 and len(out.splitlines()) == 3, (rc, len(out.splitlines()), err[:120]))
    rc, out, err = run_cli(["grep", "no-such-needle-zz", gdir], timeout=30)
    check("grep over many files returns 3 when nothing matches", rc == 3 and out == b"", (rc, out[:80], err[:80]))

    # ---------- parallel tree walk: find --limit early stop, du totals ----------
    fl = os.path.join(TMP, "find-lim")
    os.makedirs(fl)
    for i in range(30):
        open(os.path.join(fl, "f%02d.txt" % i), "w").write("x")
    rc, out, err = run_cli(["find", fl, "--limit", "7", "--json"])
    jl = {}
    try:
        jl = json.loads(out.decode("utf-8", "replace"))
    except Exception:
        pass
    check("find --limit returns exactly limit rows and truncated flag",
          rc == 0 and len(jl.get("items", [])) == 7 and jl.get("truncated") is True,
          (rc, out[:200]))
    pt = os.path.join(TMP, "par-tree")
    for a in range(12):
        for b in range(6):
            d = os.path.join(pt, "a%02d" % a, "b%d" % b)
            os.makedirs(d)
            for i in range(4):
                open(os.path.join(d, "f%d.txt" % i), "w").write("x" * 10)
    rc, out, err = run_cli(["du", pt, "-d", "1", "--json"])
    jd = {}
    try:
        jd = json.loads(out.decode("utf-8", "replace"))
    except Exception:
        pass
    root_row = (jd.get("items") or [{}])[0]
    check("du parallel dir batches totals",
          rc == 0 and root_row.get("files") == 288 and root_row.get("bytes") == 2880,
          (rc, root_row.get("files"), root_row.get("bytes")))

    # ---------- query is truly read-only ----------
    att = os.path.join(TMP, "attached.sqlite").replace("\\", "/")
    rc, out, err = run_cli(["query", db, "ATTACH DATABASE '%s' AS x" % att])
    check("query rejects ATTACH", rc != 0 and not os.path.exists(att), (rc, err[:120]))
    vac = os.path.join(TMP, "vacuum-into.sqlite").replace("\\", "/")
    rc, out, err = run_cli(["query", db, "VACUUM INTO '%s'" % vac])
    check("query rejects VACUUM INTO", rc != 0 and not os.path.exists(vac), (rc, err[:120]))
    rc, out, err = run_cli(["query", db, "SELECT count(*) AS n FROM entries", "--json"])
    nsel = -1
    try:
        nsel = json.loads(out.decode("utf-8", "replace"))["items"][0]["n"]
    except Exception:
        pass
    check("query SELECT still works", rc == 0 and nsel > 0, (rc, out[:120], err[:80]))
    t0 = time.time()
    rc, out, err = run_cli(["query", db, "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) SELECT count(*) FROM c", "--timeout", "0.2"], timeout=10)
    check("query timeout interrupts runaway SQL", rc == 1 and b"timed out" in err and time.time() - t0 < 4.0, (rc, round(time.time() - t0, 2), err[:140]))
    rc, out, err = run_cli(["query", db, "SELECT randomblob(2000000) AS b"], timeout=20)
    check("query caps large result values", rc == 1 and b"exceeds" in err, (rc, err[:140]))
    rc, out, err = run_cli(["query", db, "SELECT length(zeroblob(500000000)) AS n"], timeout=20)
    check("query enforces SQLite length limit in engine", rc == 1 and b"exceeds" in err, (rc, err[:140]))
    wide_cols = ", ".join(["1 AS c%d" % i for i in range(60)])
    wide_sql = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM r WHERE x<40000) SELECT %s FROM r" % wide_cols
    rc, out, err = run_cli(["query", db, wide_sql, "--limit", "40000"], timeout=30)
    check("query caps wide integer result set memory", rc == 1 and b"exceeds" in err, (rc, err[:140]))
    rc, out, err = run_cli(["query", db, "SELECT 1", "--limit", "200000"])
    check("query rejects excessive limit", rc == 1 and b"limit" in err, (rc, err[:140]))
    rc, out, err = run_cli(["query", db, "SELECT path FROM entries", "--limit", "1", "--json"])
    qtr = {}
    try:
        qtr = json.loads(out.decode("utf-8", "replace"))
    except Exception:
        pass
    check("query truncation is reported", rc == 0 and qtr.get("truncated") is True and b"truncated" in err, (rc, qtr.get("truncated"), err[:120]))
    # read-only WAL open must not create -wal/-shm sidecars
    import sqlite3
    wal_db = os.path.join(TMP, "wal-test.sqlite")
    wc = sqlite3.connect(wal_db)
    wc.execute("PRAGMA journal_mode=WAL")
    wc.execute("CREATE TABLE t(x)")
    wc.execute("INSERT INTO t VALUES (42)")
    wc.commit()
    wc.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    wc.close()
    for suf in ("-wal", "-shm"):
        try:
            os.remove(wal_db + suf)
        except OSError:
            pass
    had = sorted(os.listdir(TMP))
    rc, out, err = run_cli(["query", wal_db, "SELECT x FROM t"])
    now_l = sorted(os.listdir(TMP))
    check("query WAL database without creating sidecars",
          rc == 0 and b"42" in out and not os.path.exists(wal_db + "-wal") and not os.path.exists(wal_db + "-shm"),
          (rc, out[:80], err[:80], sorted(set(now_l) - set(had))))
    # MCP cancel stops a runaway query and worker stays healthy
    mq = Mcp()
    mq.init("2025-03-26")
    mq.rid += 1
    qid = mq.rid
    mq.send({"jsonrpc": "2.0", "id": qid, "method": "tools/call",
             "params": {"name": "query", "arguments": {"db": db, "sql": "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) SELECT count(*) FROM c", "timeout": 30}}})
    time.sleep(0.3)
    mq.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": qid}})
    quiet_q, resp_q = mq.await_no_id(qid, 1.5)
    alive_q = mq.req("ping", timeout=3) is not None
    tq, errq = mq.tool("query", {"db": db, "sql": "SELECT 1 AS n"}, timeout=5)
    mq.close()
    check("mcp cancel stops runaway query and suppresses result",
          quiet_q and alive_q and (not errq) and tq.splitlines()[-1].strip() == "1",
          (quiet_q, alive_q, errq, tq[:80], resp_q))

    # ---------- system tools must not resolve from the CWD ----------
    hd = os.path.join(TMP, "hijack")
    os.makedirs(hd, exist_ok=True)
    for nm in ("cmd.exe", "powershell.exe", "taskkill.exe", "explorer.exe"):
        shutil.copyfile(EXE, os.path.join(hd, nm))
    p = subprocess.run([EXE, "run", "--shell", "cmd", "echo", "HIJACK-CMD"], cwd=hd, capture_output=True, timeout=20)
    check("run shell=cmd ignores planted cwd cmd.exe", p.returncode == 0 and b"HIJACK-CMD" in p.stdout, (p.returncode, p.stdout[:100], p.stderr[:100]))
    p = subprocess.run([EXE, "run", "--shell", "ps", "Write-Output", "HIJACK-PS"], cwd=hd, capture_output=True, timeout=40)
    check("run shell=ps ignores planted cwd powershell.exe", p.returncode == 0 and b"HIJACK-PS" in p.stdout, (p.returncode, p.stdout[:100], p.stderr[:100]))

    # ---------- rm --trash keeps the recursive guard ----------
    td = os.path.join(TMP, "trashdir")
    os.makedirs(td, exist_ok=True)
    open(os.path.join(td, "f.txt"), "w").write("x")
    rc, out, err = run_cli(["rm", "--trash", td])
    check("rm --trash refuses dir without -r", rc != 0 and b"use -r" in err and os.path.isdir(td), (rc, err[:120]))
    shutil.rmtree(td, ignore_errors=True)

    # ---------- restart: held-handle kill (creation-time checked) ----------
    fake = os.path.join(TMP, "ffrtestproc.exe")
    shutil.copyfile(r"C:\Windows\System32\ping.exe", fake)
    rp = subprocess.Popen([fake, "-n", "30", "127.0.0.1"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    rc, out, err = run_cli(["restart", "ffrtestproc", "--no-relaunch", "--json"])
    rj = {}
    try:
        rj = json.loads(out.decode("utf-8", "replace"))
    except Exception:
        pass
    time.sleep(0.2)
    dead = rp.poll() is not None
    if not dead:
        rp.kill()
    check("restart kills by held handle (json)", rc == 0 and dead and rj.get("kill", [{}])[0].get("ok") is True, (rc, out[:160], err[:100]))
    rc, out, err = run_cli(["restart", "--pid", "4", "--no-relaunch", "--dry-run"])
    check("restart refuses critical process", rc != 0 and b"critical" in err, (rc, err[:140]))

    # The relaunch helper is spawned from inside `ff run`'s kill-on-close Job; it must
    # break away so its child (here cmd.exe, after a ~1 s ping) survives the job ending.
    probe = os.path.join(TMP, "relaunch-probe.txt")
    if os.path.exists(probe):
        os.remove(probe)
    cmd_exe = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), "System32", "cmd.exe")
    rc, out, err = run_cli(["run", "--", EXE, "__relaunch", "200", TMP, cmd_exe,
                            '/c ping -n 2 127.0.0.1 >nul & echo relaunch-ok> "%s"' % probe, ""], timeout=25)
    probe_txt = ""
    deadline = time.time() + 6
    while time.time() < deadline:
        if os.path.exists(probe):
            try:
                probe_txt = open(probe, encoding="utf-8", errors="replace").read().strip()
            except Exception:
                pass
            if probe_txt:
                break
        time.sleep(0.05)
    check("restart relaunch helper breaks away from the run job",
          probe_txt == "relaunch-ok", (rc, out[:120], err[:120], probe_txt))

    # ---------- MCP stdin EOF cancels a running run child (no orphan) ----------
    orphan = os.path.join(TMP, "ffrorphan.exe")
    shutil.copyfile(r"C:\Windows\System32\ping.exe", orphan)
    me = Mcp()
    me.init("2025-03-26")
    me.send({"jsonrpc": "2.0", "id": 88001, "method": "tools/call",
             "params": {"name": "run", "arguments": {"cmd": [orphan, "-n", "40", "127.0.0.1"], "shell": "none"}}})
    time.sleep(0.8)

    def _proc_running(img):
        tl = subprocess.run(["tasklist", "/FI", "IMAGENAME eq " + img, "/NH"], capture_output=True, text=True).stdout
        return img.lower() in tl.lower()

    was_running = _proc_running("ffrorphan.exe")
    t0 = time.time()
    me.p.stdin.close()
    try:
        rc_eof = me.p.wait(timeout=6)
    except subprocess.TimeoutExpired:
        rc_eof = None
        me.p.kill()
    eof_el = time.time() - t0
    time.sleep(0.2)
    still_running = _proc_running("ffrorphan.exe")
    if still_running:
        subprocess.run(["taskkill", "/IM", "ffrorphan.exe", "/F"], capture_output=True)
    check("mcp EOF exits promptly", was_running and rc_eof == 0 and eof_el < 5.0, (was_running, rc_eof, round(eof_el, 2)))
    check("mcp EOF cancels run child (no orphan)", was_running and not still_running, (was_running, still_running))

    # ---------- MCP EOF cancels a hanging fetch (curl killed, no shutdown hang) ----------
    hport, hold, client_gone = start_hang_http()
    mh = Mcp()
    mh.init("2025-03-26")
    mh.send({"jsonrpc": "2.0", "id": 88002, "method": "tools/call",
             "params": {"name": "fetch", "arguments": {"url": "http://127.0.0.1:%d/hang" % hport, "timeout": 0}}})
    time.sleep(0.6)
    t0 = time.time()
    mh.p.stdin.close()
    try:
        rc_h = mh.p.wait(timeout=4)
    except subprocess.TimeoutExpired:
        rc_h = None
        mh.p.kill()
    hang_el = time.time() - t0
    gone = client_gone.wait(2.0)
    hold.set()
    check("mcp EOF cancels hanging fetch",
          rc_h == 0 and hang_el < 2.5 and gone, (rc_h, round(hang_el, 2), gone))

    # ---------- fetch(out=PATH) also uses the Job/watcher path ----------
    port4, hold4, gone4 = start_hang_http()
    mso = Mcp()
    mso.init("2025-03-26")
    mso.rid += 1
    sid = mso.rid
    mso.send({"jsonrpc": "2.0", "id": sid, "method": "tools/call",
              "params": {"name": "fetch", "arguments": {"url": "http://127.0.0.1:%d/hang" % port4, "timeout": 0}}})
    time.sleep(0.6)
    mso.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": sid}})
    quiet_s, resp_s = mso.await_no_id(sid, 1.0)
    closed4 = gone4.wait(2.0)
    alive_s = mso.req("ping", timeout=3) is not None
    hold4.set()
    mso.close()
    check("mcp cancel terminates fetch stdout curl",
          quiet_s and closed4 and alive_s, (quiet_s, closed4, alive_s, resp_s))

    port2, hold2, gone2 = start_hang_http()
    mc = Mcp()
    mc.init("2025-03-26")
    mc.rid += 1
    fid = mc.rid
    fout = os.path.join(TMP, "fetch-hang.out")
    mc.send({"jsonrpc": "2.0", "id": fid, "method": "tools/call",
             "params": {"name": "fetch", "arguments": {"url": "http://127.0.0.1:%d/hang" % port2, "timeout": 0, "out": fout}}})
    time.sleep(0.6)
    mc.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": fid}})
    quiet_c, resp_c = mc.await_no_id(fid, 1.0)
    closed2 = gone2.wait(2.0)
    alive_c = mc.req("ping", timeout=3) is not None
    hold2.set()
    mc.close()
    check("mcp cancel terminates fetch out=PATH curl",
          quiet_c and closed2 and alive_c, (quiet_c, closed2, alive_c, resp_c))

    port3, hold3, gone3 = start_hang_http()
    meo = Mcp()
    meo.init("2025-03-26")
    meo.send({"jsonrpc": "2.0", "id": 88003, "method": "tools/call",
              "params": {"name": "fetch", "arguments": {"url": "http://127.0.0.1:%d/hang" % port3, "timeout": 0, "out": fout}}})
    time.sleep(0.6)
    t0 = time.time()
    meo.p.stdin.close()
    try:
        rc_eo = meo.p.wait(timeout=4)
    except subprocess.TimeoutExpired:
        rc_eo = None
        meo.p.kill()
    eo_el = time.time() - t0
    closed3 = gone3.wait(2.0)
    hold3.set()
    check("mcp EOF terminates fetch out=PATH curl",
          rc_eo == 0 and eo_el < 2.5 and closed3, (rc_eo, round(eo_el, 2), closed3))

    # ---------- time formatting + --since parsing (Win32 tz, no chrono) ----------
    tdir = os.path.join(TMP, "tfmt")
    os.makedirs(tdir, exist_ok=True)
    tf = os.path.join(tdir, "timefmt.txt")
    open(tf, "w").write("x")
    tstamp = 1700000000
    os.utime(tf, (tstamp, tstamp))
    want_time = time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(tstamp))
    rc, out, err = run_cli(["report", tdir, "--json"], timeout=20)
    got_time = ""
    try:
        got_time = json.loads(out.decode("utf-8", "replace"))["items"][0]["time"]
    except Exception:
        pass
    check("report time matches local time formatting", rc == 0 and got_time == want_time, (rc, got_time, want_time))

    exact = time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(tstamp))
    later = time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(tstamp + 60))
    rc, out, err = run_cli(["recent", tdir, "--since", exact, "--json"], timeout=20)
    check("recent --since exact local time includes file", rc == 0 and b"timefmt.txt" in out, (rc, out[:120], err[:80]))
    rc, out, err = run_cli(["recent", tdir, "--since", later, "--json"], timeout=20)
    check("recent --since later local time excludes file", b"timefmt.txt" not in out, (rc, out[:120], err[:80]))

    # ---------- install.ps1: converge configs, verify, CC Switch registration ----------
    import sqlite3
    ps = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), "System32", "WindowsPowerShell", "v1.0", "powershell.exe")
    if not os.path.exists(ps):
        ps = shutil.which("powershell") or "powershell"
    inst_root = os.path.join(TMP, "install")
    os.makedirs(inst_root, exist_ok=True)
    iclaude = os.path.join(inst_root, "claude.json")
    icodex = os.path.join(inst_root, "codex.toml")
    iccdb = os.path.join(inst_root, "cc.db")
    with open(iclaude, "w", encoding="utf-8") as f:
        json.dump({"mcpServers": {"other": {"command": "keep-me", "args": []}}, "theme": "dark"}, f)
    with open(icodex, "w", encoding="utf-8", newline="") as f:
        f.write('model = "x"\n'
                'developer_instructions = """\n'
                'Example config (not a real table):\n'
                '[mcp_servers.ff]\n'
                'command = "fake/inside/string"\n'
                'args = ["mcp"]\n'
                '"""\n'
                '\n'
                '[mcp_servers.other]\n'
                'command = "keep-me"\n'
                'args = []\n'
                '\n'
                '[mcp_servers.ff]\n'
                'command = "C:/old/stale/ffr.exe"\n'
                'args = ["mcp"]\n'
                'enabled = true\n'
                'startup_timeout_sec = 12\n'
                '\n'
                '[profiles.dev]\n'
                'x = 1\n')
    con = sqlite3.connect(iccdb)
    con.execute("CREATE TABLE mcp_servers (id TEXT PRIMARY KEY, name TEXT NOT NULL, server_config TEXT NOT NULL, description, homepage, docs, tags TEXT NOT NULL DEFAULT '[]', enabled_claude BOOLEAN NOT NULL DEFAULT 0, enabled_codex BOOLEAN NOT NULL DEFAULT 0)")
    con.execute("INSERT INTO mcp_servers (id,name,server_config,tags,enabled_claude,enabled_codex) VALUES (?,?,?,?,?,?)", ("other", "other", '{"type":"stdio","command":"keep-me"}', "[]", 0, 1))
    con.execute("INSERT INTO mcp_servers (id,name,server_config,tags,enabled_claude,enabled_codex) VALUES (?,?,?,?,?,?)", ("ff", "ff", '{"type":"stdio","command":"C:/old/stale/ffr.exe","args":["mcp"]}', "[]", 1, 0))
    con.commit()
    con.close()
    install_ps1 = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "install.ps1")
    inst_env = dict(os.environ)
    inst_env["PATH"] = os.path.dirname(sys.executable) + os.pathsep + inst_env.get("PATH", "")

    def _install(inst_dir):
        return subprocess.run([ps, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", install_ps1,
                               "-Exe", EXE, "-InstallDir", inst_dir, "-ClaudeConfig", iclaude,
                               "-CodexConfig", icodex, "-SkipPath", "-CcSwitchDb", iccdb],
                              capture_output=True, text=True, timeout=120, env=inst_env)

    def _db_rows():
        cc = sqlite3.connect(iccdb)
        rf = cc.execute("SELECT server_config, enabled_claude, enabled_codex FROM mcp_servers WHERE id='ff'").fetchone()
        ro = cc.execute("SELECT server_config, enabled_codex FROM mcp_servers WHERE id='other'").fetchone()
        cc.close()
        return rf, ro

    i1 = os.path.join(inst_root, "inst1")
    p1 = _install(i1)
    d1 = os.path.join(i1, "ffr.exe")
    d1f = d1.replace("\\", "/")
    try:
        c1 = json.load(open(iclaude, encoding="utf-8"))
    except Exception:
        c1 = {}
    cx1 = open(icodex, encoding="utf-8").read() if os.path.exists(icodex) else ""
    check("install.ps1 registers Claude config and verifies",
          p1.returncode == 0 and c1.get("mcpServers", {}).get("ff", {}).get("command") == d1
          and c1.get("mcpServers", {}).get("other", {}).get("command") == "keep-me" and c1.get("theme") == "dark",
          (p1.returncode, p1.stdout[-200:], p1.stderr[-200:]))
    d1c = {}
    try:
        d1c = tomllib.loads(cx1)
    except Exception:
        pass
    ff_d1 = d1c.get("mcp_servers", {}).get("ff", {})
    check("install.ps1 converges stale Codex [mcp_servers.ff] (TOML-safe)",
          p1.returncode == 0 and isinstance(ff_d1, dict) and ff_d1.get("command") == d1f
          and ff_d1.get("args") == ["mcp"]
          and "fake/inside/string" in d1c.get("developer_instructions", "")
          and "C:/old/stale/ffr.exe" not in cx1
          and ff_d1.get("enabled") is True and ff_d1.get("startup_timeout_sec") == 12
          and d1c.get("mcp_servers", {}).get("other", {}).get("command") == "keep-me"
          and d1c.get("profiles", {}).get("dev", {}).get("x") == 1, cx1[:400])

    helper_py = os.path.join(os.path.dirname(os.path.abspath(install_ps1)), "install_helper.py")
    codex_fake = os.path.join(inst_root, "codex_fake_only.toml")
    with open(codex_fake, "w", encoding="utf-8", newline="") as f:
        f.write('developer_instructions = """\n'
                '[mcp_servers.ff]\n'
                'command = "still/fake"\n'
                'args = ["mcp"]\n'
                '"""\n'
                '\n'
                '[profiles.p]\n'
                'y = 2\n')
    hp = subprocess.run([sys.executable, helper_py, "codex", codex_fake, d1], capture_output=True, text=True, timeout=30)
    hd = {}
    try:
        hd = tomllib.loads(open(codex_fake, encoding="utf-8").read())
    except Exception:
        pass
    check("install helper adds real ff table after multiline-string sample",
          hp.returncode == 0 and "still/fake" in hd.get("developer_instructions", "")
          and hd.get("mcp_servers", {}).get("ff", {}).get("command") == d1f
          and hd.get("profiles", {}).get("p", {}).get("y") == 2,
          (hp.returncode, hp.stdout, hp.stderr[:200], hd))
    check("install.ps1 backs up replaced configs",
          any(x.startswith("claude.json.bak-") for x in os.listdir(inst_root))
          and any(x.startswith("codex.toml.bak-") for x in os.listdir(inst_root)),
          os.listdir(inst_root))
    r1 = o1 = None
    sc1 = {}
    try:
        r1, o1 = _db_rows()
        sc1 = json.loads(r1[0]) if r1 else {}
    except Exception:
        pass
    check("install.ps1 CC Switch upsert (path, enabled_codex=1, flags preserved)",
          sc1.get("command") == d1 and sc1.get("args") == ["mcp"] and sc1.get("type") == "stdio"
          and r1 is not None and bool(r1[2]) and bool(r1[1])
          and o1 is not None and o1[0] == '{"type":"stdio","command":"keep-me"}' and bool(o1[1]),
          (r1, o1))

    i2 = os.path.join(inst_root, "inst2")
    p2 = _install(i2)
    d2 = os.path.join(i2, "ffr.exe")
    d2f = d2.replace("\\", "/")
    try:
        c2 = json.load(open(iclaude, encoding="utf-8"))
    except Exception:
        c2 = {}
    cx2 = open(icodex, encoding="utf-8").read() if os.path.exists(icodex) else ""
    d2c = {}
    try:
        d2c = tomllib.loads(cx2)
    except Exception:
        pass
    ff_d2 = d2c.get("mcp_servers", {}).get("ff", {})
    r2 = None
    sc2 = {}
    try:
        r2, _ = _db_rows()
        sc2 = json.loads(r2[0]) if r2 else {}
    except Exception:
        pass
    check("install.ps1 re-run converges Codex/Claude/CC Switch to new dir",
          p2.returncode == 0 and isinstance(ff_d2, dict) and ff_d2.get("command") == d2f
          and ff_d2.get("args") == ["mcp"]
          and "fake/inside/string" in d2c.get("developer_instructions", "")
          and ff_d2.get("enabled") is True and ff_d2.get("startup_timeout_sec") == 12
          and (d1f not in cx2)
          and c2.get("mcpServers", {}).get("ff", {}).get("command") == d2 and sc2.get("command") == d2,
          (p2.returncode, cx2[:200], c2.get("mcpServers", {}).get("ff")))

    missing_db = os.path.join(inst_root, "nonexistent.db")
    p_miss = subprocess.run([ps, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", install_ps1,
                             "-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst3"),
                             "-SkipClaude", "-SkipCodex", "-SkipPath", "-CcSwitchDb", missing_db],
                            capture_output=True, text=True, timeout=120, env=inst_env)
    check("install.ps1 explicit missing -CcSwitchDb fails",
          p_miss.returncode != 0 and "CC Switch database not found" in (p_miss.stdout + p_miss.stderr),
          (p_miss.returncode, p_miss.stdout[-160:], p_miss.stderr[-160:]))
    p_skip = subprocess.run([ps, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", install_ps1,
                             "-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst4"),
                             "-SkipClaude", "-SkipCodex", "-SkipPath", "-SkipCcSwitch"],
                            capture_output=True, text=True, timeout=120, env=inst_env)
    check("install.ps1 -SkipCcSwitch explicitly succeeds",
          p_skip.returncode == 0, (p_skip.returncode, p_skip.stdout[-160:], p_skip.stderr[-160:]))
    bad_db = os.path.join(inst_root, "cc_no_enabled.db")
    bc = sqlite3.connect(bad_db)
    bc.execute("CREATE TABLE mcp_servers (id TEXT PRIMARY KEY, name TEXT NOT NULL, server_config TEXT NOT NULL)")
    bc.commit()
    bc.close()
    p_bad = subprocess.run([ps, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", install_ps1,
                            "-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst5"),
                            "-SkipClaude", "-SkipCodex", "-SkipPath", "-CcSwitchDb", bad_db],
                           capture_output=True, text=True, timeout=120, env=inst_env)
    check("install.ps1 CC Switch schema without enabled_codex fails",
          p_bad.returncode != 0 and "enabled_codex" in (p_bad.stdout + p_bad.stderr),
          (p_bad.returncode, p_bad.stdout[-160:], p_bad.stderr[-220:]))

    # ---------- install.ps1: missing harness skipped by default; opt-in strict/prompt ----------
    # Isolated HOME/APPDATA with no Claude dir, no ~/.codex and no ~/.cc-switch, plus a PATH
    # whose python shims always fail: a plain install must succeed without any harness or Python.
    nohome = os.path.join(inst_root, "nohome")
    noapp = os.path.join(inst_root, "noappdata")
    nolocal = os.path.join(inst_root, "nolocalappdata")
    nopy = os.path.join(inst_root, "nopy")
    for _d in (nohome, noapp, nolocal, nopy):
        os.makedirs(_d, exist_ok=True)
    for _n in ("python.cmd", "python3.cmd", "py.cmd"):
        with open(os.path.join(nopy, _n), "w", encoding="ascii", newline="") as _f:
            _f.write("@exit /b 1\r\n")
    bare_env = dict(inst_env)
    bare_env["USERPROFILE"] = nohome
    bare_env["APPDATA"] = noapp
    bare_env["LOCALAPPDATA"] = nolocal
    bare_env["PATH"] = nopy
    bare_env["FFR_COSIGN"] = ""

    def _ps(args, env=None, stdin=None):
        return subprocess.run([ps, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", install_ps1] + args,
                              capture_output=True, text=True, timeout=120, env=env or inst_env,
                              input=stdin)

    p_none = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_noharness"), "-SkipPath"], bare_env)
    none_out = p_none.stdout + p_none.stderr
    check("install.ps1 skips missing Claude/Codex/CC Switch with exit 0 (no Python needed)",
          p_none.returncode == 0
          and "Claude Desktop not found - skipped" in none_out
          and "Codex not found - skipped" in none_out
          and "CC Switch not found - skipped" in none_out
          and not os.path.exists(os.path.join(noapp, "Claude"))
          and not os.path.exists(os.path.join(nohome, ".codex"))
          and not os.path.exists(os.path.join(nohome, ".cc-switch")),
          (p_none.returncode, none_out[-400:]))

    check("install.ps1 notices missing cosign (sigstore stays optional)",
          p_none.returncode == 0 and "cosign not found" in none_out,
          none_out[-300:])

    cosign_dir = os.path.join(inst_root, "cosign_bin")
    os.makedirs(cosign_dir, exist_ok=True)
    with open(os.path.join(cosign_dir, "cosign.cmd"), "w", encoding="ascii", newline="") as _f:
        _f.write("@echo cosign version 0.0-fake\r\n@exit /b 0\r\n")
    cosign_env = dict(bare_env)
    cosign_env["PATH"] = cosign_dir
    p_cs_found = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_cosign_detect"), "-SkipPath",
                      "-SkipClaude", "-SkipCodex", "-SkipCcSwitch"], cosign_env)
    cs_found_out = p_cs_found.stdout + p_cs_found.stderr
    check("install.ps1 reports a cosign binary found on PATH",
          p_cs_found.returncode == 0 and "cosign found" in cs_found_out and "cosign not found" not in cs_found_out,
          (p_cs_found.returncode, cs_found_out[-300:]))

    cosign_win_dir = os.path.join(inst_root, "cosign_win_bin")
    os.makedirs(cosign_win_dir, exist_ok=True)
    with open(os.path.join(cosign_win_dir, "cosign-windows-amd64.cmd"), "w", encoding="ascii", newline="") as _f:
        _f.write("@echo cosign version 0.0-fake\r\n@exit /b 0\r\n")
    cosign_win_env = dict(bare_env)
    cosign_win_env["PATH"] = cosign_win_dir
    p_cs_win = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_cosign_winnamed"), "-SkipPath",
                    "-SkipClaude", "-SkipCodex", "-SkipCcSwitch"], cosign_win_env)
    cs_win_out = p_cs_win.stdout + p_cs_win.stderr
    check("install.ps1 reports a winget-style cosign-windows-amd64 binary found on PATH",
          p_cs_win.returncode == 0 and "cosign found" in cs_win_out and "cosign not found" not in cs_win_out,
          (p_cs_win.returncode, cs_win_out[-300:]))

    p_cs_have = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_cosign_present"), "-SkipPath",
                     "-SkipClaude", "-SkipCodex", "-SkipCcSwitch", "-InstallCosign"], cosign_env)
    cs_have_out = p_cs_have.stdout + p_cs_have.stderr
    check("install.ps1 -InstallCosign reuses an existing cosign",
          p_cs_have.returncode == 0 and "cosign already present" in cs_have_out,
          (p_cs_have.returncode, cs_have_out[-300:]))

    p_req = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_req"), "-SkipPath",
                 "-SkipClaude", "-SkipCodex", "-RequireCcSwitch"], bare_env)
    check("install.ps1 -RequireCcSwitch fails when CC Switch is missing",
          p_req.returncode != 0 and "CC Switch database not found" in (p_req.stdout + p_req.stderr)
          and "-RequireCcSwitch" in (p_req.stdout + p_req.stderr),
          (p_req.returncode, (p_req.stdout + p_req.stderr)[-260:]))

    p_reqx = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_reqx"), "-SkipPath",
                  "-SkipClaude", "-RequireCodex"], bare_env)
    check("install.ps1 -RequireCodex fails when Codex is missing",
          p_reqx.returncode != 0 and "Codex not found" in (p_reqx.stdout + p_reqx.stderr)
          and "-RequireCodex" in (p_reqx.stdout + p_reqx.stderr),
          (p_reqx.returncode, (p_reqx.stdout + p_reqx.stderr)[-260:]))

    p_strict = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_strict"), "-SkipPath", "-Strict"], bare_env)
    check("install.ps1 -Strict fails when harnesses are missing",
          p_strict.returncode != 0 and "Claude Desktop not found" in (p_strict.stdout + p_strict.stderr),
          (p_strict.returncode, (p_strict.stdout + p_strict.stderr)[-260:]))

    p_prompt_no = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_prompt_no"), "-SkipPath",
                       "-SkipClaude", "-SkipCodex", "-PromptMissing"], bare_env, stdin="n\n")
    check("install.ps1 -PromptMissing answering n fails on missing CC Switch",
          p_prompt_no.returncode != 0 and "CC Switch database not found" in (p_prompt_no.stdout + p_prompt_no.stderr)
          and "Skip? [Y/n]" in (p_prompt_no.stdout + p_prompt_no.stderr),
          (p_prompt_no.returncode, (p_prompt_no.stdout + p_prompt_no.stderr)[-260:]))

    p_prompt_yes = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_prompt_yes"), "-SkipPath",
                        "-SkipClaude", "-SkipCodex", "-PromptMissing"], bare_env, stdin="\n")
    check("install.ps1 -PromptMissing defaults to skip on Enter",
          p_prompt_yes.returncode == 0 and "CC Switch not found - skipped" in (p_prompt_yes.stdout + p_prompt_yes.stderr),
          (p_prompt_yes.returncode, (p_prompt_yes.stdout + p_prompt_yes.stderr)[-260:]))

    p_cl = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_explicit_claude"), "-SkipPath",
                "-SkipCodex", "-SkipCcSwitch", "-ClaudeConfig", os.path.join(inst_root, "no_such_claude.json")], bare_env)
    check("install.ps1 explicit missing -ClaudeConfig fails",
          p_cl.returncode != 0 and "Claude config not found" in (p_cl.stdout + p_cl.stderr),
          (p_cl.returncode, (p_cl.stdout + p_cl.stderr)[-260:]))

    p_cx = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_explicit_codex"), "-SkipPath",
                "-SkipClaude", "-SkipCcSwitch", "-CodexConfig", os.path.join(inst_root, "no_such_dir", "config.toml")], bare_env)
    check("install.ps1 explicit -CodexConfig in missing directory fails",
          p_cx.returncode != 0 and "Codex config not found" in (p_cx.stdout + p_cx.stderr),
          (p_cx.returncode, (p_cx.stdout + p_cx.stderr)[-260:]))

    p_nopy = _ps(["-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst_nopy"), "-SkipPath",
                  "-SkipCcSwitch", "-ClaudeConfig", iclaude, "-CodexConfig", icodex], bare_env)
    check("install.ps1 existing Codex config without Python 3.11+ fails",
          p_nopy.returncode != 0 and "No working Python 3.11+" in (p_nopy.stdout + p_nopy.stderr),
          (p_nopy.returncode, (p_nopy.stdout + p_nopy.stderr)[-260:]))

    fake_exe = os.path.join(inst_root, "notffr.exe")
    shutil.copyfile(r"C:\Windows\System32\ping.exe", fake_exe)
    bad_inst_dir = os.path.join(inst_root, "inst_bad_exe")
    p_badexe = subprocess.run([ps, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", install_ps1,
                               "-Exe", fake_exe, "-InstallDir", bad_inst_dir,
                               "-SkipClaude", "-SkipCodex", "-SkipPath", "-SkipCcSwitch"],
                              capture_output=True, text=True, timeout=120, env=inst_env)
    check("install.ps1 rejects unverified/non-ffr exe",
          p_badexe.returncode != 0 and not os.path.exists(os.path.join(bad_inst_dir, "ffr.exe")),
          (p_badexe.returncode, (p_badexe.stdout + p_badexe.stderr)[-200:]))

    # ---------- svc: fast default (enum-only) vs --full ----------
    rc, out, err = run_cli(["svc", "--json", "--filter", "Spooler"])
    si = []
    try:
        si = json.loads(out.decode("utf-8", "replace")).get("items", [])
    except Exception:
        pass
    check("svc default omits config fields",
          rc == 0 and len(si) >= 1 and "name" in si[0] and "state" in si[0] and "pid" in si[0]
          and "start" not in si[0] and "path" not in si[0] and "account" not in si[0],
          (rc, out[:200]))
    rc, out, err = run_cli(["svc", "--json", "--filter", "Spooler", "--full"])
    sf = []
    try:
        sf = json.loads(out.decode("utf-8", "replace")).get("items", [])
    except Exception:
        pass
    check("svc --full includes start/path/account",
          rc == 0 and len(sf) >= 1 and all(k in sf[0] for k in ("start", "path", "account", "display")),
          (rc, out[:240]))
    rc, out, err = run_cli(["svc", "--filter", "Spooler", "--full"])
    check("ffi svc --full", rc == 0 and b"Spooler" in out and b"running" in out, rc)
    m = Mcp()
    m.init("2025-03-26")
    text, is_err = m.tool("svc", {"filter": "Spooler", "full": True, "json": True}, timeout=10)
    m.close()
    msvc_ok = False
    try:
        msvc_ok = (not is_err) and "start" in json.loads(text).get("items", [{}])[0]
    except Exception:
        msvc_ok = False
    check("mcp svc full=true returns config fields", msvc_ok, text[:200])

    # ---------- update: manifest check / apply / checksum / sigstore gating ----------
    import http.server
    upd_srv = os.path.join(TMP, "upd_srv")
    os.makedirs(upd_srv, exist_ok=True)
    upd_dummy = b"FFR-UPDATE-TEST-BINARY-" + b"x" * 512
    upd_sha = hashlib.sha256(upd_dummy).hexdigest()
    open(os.path.join(upd_srv, "ffr.exe"), "wb").write(upd_dummy)
    open(os.path.join(upd_srv, "ffr.exe.sigstore.json"), "w", encoding="utf-8").write("{}")

    def write_upd_manifest(version="99.0.0", sha=None, sigstore=None):
        exe_j = {"name": "ffr.exe", "size": len(upd_dummy), "sha256": sha or upd_sha}
        if sigstore:
            exe_j["sigstore"] = sigstore
        open(os.path.join(upd_srv, "latest.json"), "w", encoding="utf-8").write(json.dumps({
            "schema": 1, "version": version, "tag": "v" + version,
            "published_at": "2026-12-28T00:00:00Z", "exe": exe_j}))
    write_upd_manifest()

    class _UpdHandler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *a, **k):
            super().__init__(*a, directory=upd_srv, **k)
        def log_message(self, *a):
            pass
    usrv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _UpdHandler)
    threading.Thread(target=usrv.serve_forever, daemon=True).start()
    ubase = "http://127.0.0.1:%d/" % usrv.server_address[1]
    orig_exe = open(EXE, "rb").read()
    upd_round = [0]

    def fresh_upd_exe():
        upd_round[0] += 1
        d = os.path.join(TMP, "upd_run_%d" % upd_round[0])
        os.makedirs(d, exist_ok=True)
        dst = os.path.join(d, "ffr.exe")
        shutil.copyfile(EXE, dst)
        return dst, d

    def upd_env(state_name, bg=False, **kw):
        nopath_def = os.path.join(TMP, "upd_nopath_default")
        os.makedirs(nopath_def, exist_ok=True)
        e = dict(os.environ)
        if bg:
            e.pop("FFR_NO_UPDATE_CHECK", None)
        e["FFR_UPDATE_BASE_URL"] = ubase
        e["FFR_UPDATE_STATE"] = os.path.join(TMP, state_name + ".json")
        e["FFR_COSIGN"] = ""
        e["PATH"] = nopath_def
        e.update(kw)
        return e

    def urun(exe, args, env, timeout=40):
        p = subprocess.run([exe] + args, capture_output=True, timeout=timeout, env=env)
        return p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")

    def ujson(out):
        try:
            return json.loads(out)
        except Exception:
            return {}

    try:
        exe1, dir1 = fresh_upd_exe()
        env1 = upd_env("upd_state_main")
        rc, out, err = urun(exe1, ["update", "--status", "--json"], env1)
        s0 = ujson(out)
        check("update status initial",
              rc == 0 and s0.get("current_version") == "1.0.3-rust" and s0.get("auto_update") is False
              and s0.get("state_file") == env1["FFR_UPDATE_STATE"], (rc, out[:200], err[:160]))
        rc, out, err = urun(exe1, ["update", "--auto", "on", "--json"], env1)
        rc2, out2, _ = urun(exe1, ["update", "--status", "--json"], env1)
        s1 = ujson(out2)
        rc3, _, _ = urun(exe1, ["update", "--auto", "off", "--json"], env1)
        rc4, out4, _ = urun(exe1, ["update", "--status", "--json"], env1)
        check("update auto on/off persists",
              rc == 0 and rc2 == 0 and s1.get("auto_update") is True and rc3 == 0 and rc4 == 0
              and ujson(out4).get("auto_update") is False, (rc, out, out2, out4))
        rc, out, err = urun(exe1, ["update", "--check", "--json"], env1)
        cj = ujson(out)
        check("update check reports newer manifest",
              rc == 0 and cj.get("update_available") is True and cj.get("latest_version") == "99.0.0"
              and cj.get("sha256") == upd_sha and open(exe1, "rb").read() == orig_exe,
              (rc, out[:200], err[:160]))
        rc, out, err = urun(exe1, ["update", "--json"], env1)
        aj = ujson(out)
        baks = [f for f in os.listdir(dir1) if ".bak-" in f]
        replaced = open(exe1, "rb").read() == upd_dummy
        restored = bool(baks) and open(os.path.join(dir1, baks[0]), "rb").read() == orig_exe
        check("update apply replaces exe and keeps verified backup",
              rc == 0 and aj.get("updated") is True and aj.get("sha256") == upd_sha and replaced and restored,
              (rc, out[:240], err[:180], baks))

        write_upd_manifest(version="1.0.3")
        exe2, dir2 = fresh_upd_exe()
        env2 = upd_env("upd_state_same")
        rc, out, err = urun(exe2, ["update", "--json"], env2)
        sj = ujson(out)
        check("update up-to-date is a no-op",
              rc == 0 and sj.get("up_to_date") is True and sj.get("updated") is False
              and open(exe2, "rb").read() == orig_exe, (rc, out[:200], err[:160]))
        rc, out, err = urun(exe2, ["update", "--force", "--json"], env2)
        fj = ujson(out)
        check("update --force reinstalls",
              rc == 0 and fj.get("updated") is True and open(exe2, "rb").read() == upd_dummy,
              (rc, out[:200], err[:160]))

        write_upd_manifest(version="99.0.0", sha="0" * 64)
        exe3, dir3 = fresh_upd_exe()
        rc, out, err = urun(exe3, ["update", "--json"], upd_env("upd_state_badsha"))
        check("update rejects sha256 mismatch",
              rc != 0 and "SHA-256 mismatch" in err and open(exe3, "rb").read() == orig_exe,
              (rc, err[:200]))

        nopath = os.path.join(TMP, "upd_nopath")
        os.makedirs(nopath, exist_ok=True)
        write_upd_manifest(version="99.0.0")
        exe4, dir4 = fresh_upd_exe()
        rc, out, err = urun(exe4, ["update", "--sigstore", "--json"], upd_env("upd_state_sig1", PATH=nopath))
        check("update --sigstore requires bundle in manifest",
              rc != 0 and "no Sigstore bundle" in err and open(exe4, "rb").read() == orig_exe,
              (rc, err[:200]))
        write_upd_manifest(version="99.0.0", sigstore="ffr.exe.sigstore.json")
        exe5, dir5 = fresh_upd_exe()
        rc, out, err = urun(exe5, ["update", "--sigstore", "--json"], upd_env("upd_state_sig2", PATH=nopath))
        check("update --sigstore fails when cosign missing",
              rc != 0 and "cosign was not found" in err and open(exe5, "rb").read() == orig_exe,
              (rc, err[:200]))
        rc, out, err = urun(exe5, ["update", "--json"], upd_env("upd_state_sig3", PATH=nopath))
        sj = ujson(out)
        check("update without cosign records skipped sigstore",
              rc == 0 and sj.get("updated") is True and "skipped" in str(sj.get("sigstore", ""))
              and open(exe5, "rb").read() == upd_dummy, (rc, out[:240], err[:160]))

        # userinfo localhost bypass must be rejected
        exe_badurl, _ = fresh_upd_exe()
        rc, out, err = urun(exe_badurl, ["update", "--check", "--json"],
                            upd_env("upd_state_badurl", FFR_UPDATE_BASE_URL="http://localhost:@example.com/"))
        check("update rejects userinfo localhost bypass URL",
              rc != 0 and "https://" in err, (rc, err[:200]))

        # manifest tag/version mismatch must be rejected
        open(os.path.join(upd_srv, "latest.json"), "w", encoding="utf-8").write(json.dumps({
            "schema": 1, "version": "99.0.0", "tag": "v1.0.0",
            "published_at": "2026-12-28T00:00:00Z",
            "exe": {"name": "ffr.exe", "size": len(upd_dummy), "sha256": upd_sha}}))
        exe_mismatch, _ = fresh_upd_exe()
        rc, out, err = urun(exe_mismatch, ["update", "--check", "--json"], upd_env("upd_state_mismatch"))
        check("update rejects manifest tag/version mismatch",
              rc != 0 and "does not match version" in err, (rc, err[:200]))

        # when cosign is present, missing sigstore bundle must be refused (no silent downgrade)
        write_upd_manifest(version="99.0.0", sigstore=None)
        dummy_cosign = os.path.join(TMP, "fake-cosign.cmd")
        open(dummy_cosign, "w", encoding="ascii").write("@exit /b 0\r\n")
        exe_downgrade, _ = fresh_upd_exe()
        rc, out, err = urun(exe_downgrade, ["update", "--json"],
                            upd_env("upd_state_downgrade", FFR_COSIGN=dummy_cosign))
        check("update refuses missing sigstore bundle when cosign is installed",
              rc != 0 and "refusing unverified update" in err and open(exe_downgrade, "rb").read() == orig_exe,
              (rc, err[:200]))

        write_upd_manifest(version="99.0.0")
        menv = upd_env("upd_state_mcp")
        m = Mcp(env=menv)
        m.init("2025-03-26")
        text, is_err = m.tool("update", {"action": "check", "json": True}, timeout=20)
        uj = ujson(text)
        text2, is_err2 = m.tool("update", {"action": "status", "json": True}, timeout=10)
        uj2 = ujson(text2)
        text3, is_err3 = m.tool("update", {"action": "auto", "auto": True, "json": True}, timeout=10)
        uj3 = ujson(text3)
        m.close()
        check("mcp update tool check/status/auto",
              (not is_err) and uj.get("update_available") is True and (not is_err2)
              and uj2.get("latest_version") == "99.0.0" and (not is_err3) and uj3.get("auto_update") is True,
              (text[:160], text2[:160], text3[:160]))

        benv = upd_env("upd_state_bg", bg=True)
        mb = Mcp(env=benv)
        mb.init("2025-03-26")
        bg_ok = False
        deadline = time.time() + 10
        while time.time() < deadline:
            if os.path.exists(benv["FFR_UPDATE_STATE"]):
                try:
                    bj = json.load(open(benv["FFR_UPDATE_STATE"], encoding="utf-8"))
                    if bj.get("last_check", 0) > 0 and (bj.get("latest") or {}).get("version") == "99.0.0":
                        bg_ok = True
                        break
                except Exception:
                    pass
            time.sleep(0.2)
        time.sleep(0.3)
        mb.close()
        try:
            berr = mb.p.stderr.read().decode("utf-8", "replace")
        except Exception:
            berr = ""
        check("mcp background update check writes cache and notice",
              bg_ok and "update available" in berr and open(EXE, "rb").read() == orig_exe,
              (bg_ok, berr[:200]))
    finally:
        usrv.shutdown()
        usrv.server_close()

    # ---------- FFI smoke ----------
    rc, out, err = run_cli(["sysinfo", "--json"])
    check("ffi sysinfo", rc == 0 and b'"host"' in out, rc)
    rc, out, err = run_cli(["svc", "--filter", "Spooler"])
    check("ffi svc", rc == 0 and b"Spooler" in out, rc)
    rc, out, err = run_cli(["net", "--listen", "--json"])
    check("ffi net", rc == 0 and b'"items"' in out, rc)
    rc, out, err = run_cli(["eventlog", "--max", "2", "--json"])
    check("ffi eventlog", rc == 0 and out.startswith(b"{"), rc)
    rc, out, err = run_cli(["handles", EXE])
    check("ffi handles", rc == 0 and len(out) > 0, rc)
    rc, out, err = run_cli(["reg", r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion", "--value", "CurrentBuild"])
    check("ffi reg", rc == 0, (rc, out[:80]))


if __name__ == "__main__":
    try:
        main()
    finally:
        shutil.rmtree(TMP, ignore_errors=True)
    bad = [r for r in RESULTS if not r[1]]
    print("=" * 50)
    print("TOTAL %d  PASS %d  FAIL %d" % (len(RESULTS), len(RESULTS) - len(bad), len(bad)))
    sys.exit(1 if bad else 0)
