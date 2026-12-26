#!/usr/bin/env python3
"""ffr integration tests: MCP protocol/schema + filesystem safety + FFI smoke.

Usage: python test_ffr.py <path\\to\\ffr.exe> [path-to-ffr.exe is required
unless an ffr.exe is on PATH]
Build first (cargo build --release --target x86_64-pc-windows-msvc) and pass
the resulting exe path.
"""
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
import tomllib

EXE = sys.argv[1] if len(sys.argv) > 1 else "ffr.exe"
TMP = tempfile.mkdtemp(prefix="ff-test-")
RESULTS = []


def check(name, cond, detail=""):
    RESULTS.append((name, bool(cond), detail))
    print(("PASS " if cond else "FAIL ") + name + ((" :: " + str(detail)[:200]) if detail and not cond else ""))


def run_cli(args, timeout=30, stdin=None):
    p = subprocess.run([EXE] + args, capture_output=True, timeout=timeout, input=stdin)
    return p.returncode, p.stdout, p.stderr


def run_cli_file(args, timeout=30):
    """stdout/stderr to files: for `job start`, whose background child inherits pipe handles."""
    out = os.path.join(TMP, "_out.txt")
    err = os.path.join(TMP, "_err.txt")
    with open(out, "wb") as fo, open(err, "wb") as fe:
        p = subprocess.run([EXE] + args, stdout=fo, stderr=fe, timeout=timeout)
    return p.returncode, open(out, "rb").read(), open(err, "rb").read()


class Mcp:
    def __init__(self):
        self.p = subprocess.Popen([EXE, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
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
    # ---------- basic ----------
    rc, out, err = run_cli(["--version"])
    check("version", rc == 0 and out.strip().startswith(b"ff 3."), out)

    # ---------- MCP: protocol negotiation ----------
    m = Mcp()
    r = m.init("9999-01-01")
    ver = r["result"].get("protocolVersion")
    check("mcp init unknown version not echoed", ver == "2025-03-26", ver)
    r = m.req("tools/list")
    tools = r["result"]["tools"]
    names = [t["name"] for t in tools]
    check("mcp tools count 36", len(tools) == 36, len(tools))
    check("mcp has restart", "restart" in names and "batch" in names and "write" in names)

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

    m.rid += 1
    rid2 = m.rid
    m.send({"jsonrpc": "2.0", "id": rid2, "method": "tools/call", "params": {"name": "run", "arguments": {"cmd": "ping -n 30 127.0.0.1", "shell": "cmd"}}})
    time.sleep(0.3)
    m.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": rid2}})
    quiet2, rresp = m.await_no_id(rid2, 2.0)
    alive_r = m.req("ping", timeout=3) is not None
    check("mcp cancel kills running run and suppresses result", quiet2 and alive_r, rresp)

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
    m.close()

    # ---------- run timeout kills the tree ----------
    t0 = time.time()
    rc, out, err = run_cli(["run", "--shell", "cmd", "--timeout", "0.6", "ping -n 20 127.0.0.1"], timeout=15)
    el = time.time() - t0
    check("run timeout kills tree fast", rc == 124 and el < 4.0, (rc, round(el, 2)))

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
          and (d1f not in cx2)
          and c2.get("mcpServers", {}).get("ff", {}).get("command") == d2 and sc2.get("command") == d2,
          (p2.returncode, cx2[:200], c2.get("mcpServers", {}).get("ff")))

    missing_db = os.path.join(inst_root, "nonexistent.db")
    p_miss = subprocess.run([ps, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", install_ps1,
                             "-Exe", EXE, "-InstallDir", os.path.join(inst_root, "inst3"),
                             "-SkipClaude", "-SkipCodex", "-SkipPath", "-CcSwitchDb", missing_db],
                            capture_output=True, text=True, timeout=120, env=inst_env)
    check("install.ps1 missing CC Switch DB fails by default",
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
