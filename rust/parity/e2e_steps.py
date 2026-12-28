#!/usr/bin/env python3
"""End-to-end test of the step feed on a scratch database: the PostToolUse
hook's safe lines, the session's step on ui.room and ui.projects, the
now.step push, and the hook failing open with no daemon. Prints the hook's
time per tool call.

  python3 -I e2e_steps.py <scratch-dir>
"""
import json
import os
import shutil
import socket
import sqlite3
import statistics
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.environ.get("THINKTANK_BIN") or os.path.join(HERE, "..", "bin", "thinktank")
WORK = sys.argv[1]
assert "thinktank" in WORK and not WORK.endswith(".thinktank")
if os.path.exists(WORK):
    shutil.rmtree(WORK)
os.makedirs(WORK)
DB = os.path.join(WORK, "thinktank.db")
ENV = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
ENV.update({"THINKTANK_DB": DB, "THINKTANK_EMBED": "minilm", "THINKTANK_IDLE_EXIT_SECS": "30"})
A = "local_aaaaaaaa-0000-4000-8000-000000000001"   # has an MCP session
B = "local_bbbbbbbb-0000-4000-8000-000000000002"   # only ever seen through steps
SECRET = "sk-ant-REDACTEDREDACTEDREDACTED12"
fails = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f"  -> {str(detail)[:400]}"))
    if not ok:
        fails.append(name)


def hook(session, payload, env=None):
    e = dict(env or ENV, CLAUDE_CODE_HOST_SESSION_ID=session)
    t0 = time.perf_counter()
    p = subprocess.run([RUST, "hook", "step"], input=json.dumps(payload), env=e, capture_output=True, text=True, timeout=15)
    return p, (time.perf_counter() - t0) * 1000


def conn(role="ui"):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(os.path.join(WORK, "daemon.sock"))
    r, w = s.makefile("r"), s.makefile("w")
    w.write(json.dumps({"op": "hello", "id": 0, "role": role}) + "\n")
    w.flush()
    r.readline()
    return s, r, w


def ui(op, **args):
    s, r, w = conn()
    w.write(json.dumps({"op": op, "id": 1, **args}) + "\n")
    w.flush()
    while True:
        m = json.loads(r.readline())
        if m.get("id") == 1:
            s.close()
            return m


# A daemon and session A through MCP (so A is on the board with a name).
mcp_env = dict(ENV, CLAUDECODE="1", CLAUDE_CODE_HOST_SESSION_ID=A)
mcp = subprocess.Popen([RUST, "serve"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=mcp_env, text=True)
mcp.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "e2e"}}}) + "\n")
mcp.stdin.flush()
mcp.stdout.readline()
mcp.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "memory_resume", "arguments": {"project": "demo"}}}) + "\n")
mcp.stdin.flush()
mcp.stdout.readline()

# Watch the push stream.
pushes, lock = [], threading.Lock()
ps, pr, pw = conn()
pw.write(json.dumps({"op": "ui.subscribe", "id": 1, "topics": ["now"]}) + "\n")
pw.flush()
pr.readline()


def listen():
    for line in pr:
        m = json.loads(line)
        if m.get("push") == "now.step":
            m["arrived"] = time.time()
            with lock:
                pushes.append(m)


threading.Thread(target=listen, daemon=True).start()

base = {"hook_event_name": "PostToolUse", "cwd": "/w/demo", "tool_response": {"stdout": "private output " + SECRET}}
p, _ = hook(A, dict(base, tool_name="Bash", tool_input={"command": f"curl -H 'x-api-key: {SECRET}' https://u:pw@host/x", "description": "Upload the build"}))
check("hook prints nothing and exits 0", p.returncode == 0 and p.stdout == "", (p.returncode, p.stdout))
hook(B, dict(base, cwd="/w/other", tool_name="Read", tool_input={"file_path": "/Users/x/work/other/secrets.env"}))
time.sleep(0.3)
room = ui("ui.room")["data"]
agents = {a["session"]: a for a in room["agents"]}
check("ui.room with no project lists every session", A in agents and B in agents and room["project"] is None, list(agents))
check("A: step from the agent's own description, working", agents.get(A, {}).get("step") == "Upload the build" and agents[A]["tool"] == "Bash" and agents[A]["state"] == "working", agents.get(A))
check("B: file name only, and a step-only session still shows", agents.get(B, {}).get("step") == "Reading secrets.env" and agents[B]["project"] == "other", agents.get(B))
check("step_ms is recent", abs(agents.get(A, {}).get("step_ms", 0) / 1000 - time.time()) < 10, agents.get(A))
check("ui.room per project still filters", [a["session"] for a in ui("ui.room", project="other")["data"]["agents"]] == [B])
check("ui.projects agents carry steps", any(a.get("step") for t in ui("ui.projects")["data"]["projects"] for a in t["top_active"]))

hook(A, dict(base, tool_name="mcp__thinktank__memory_save", tool_input={"text": SECRET}))
hook(A, {"hook_event_name": "UserPromptSubmit", "cwd": "/w/demo", "prompt": "private words " + SECRET})
end = time.time() + 4
while time.time() < end and not any(m["data"]["session"] == A and m["data"]["step"] == "Reading your message" for m in pushes):
    time.sleep(0.1)
with lock:
    mine = [m for m in pushes if m["data"]["session"] == A]
check("now.step pushes with the full session id", any(m["data"]["step"] == "Reading your message" for m in mine) and all(m["data"]["session"] == A for m in mine), mine[-3:])
times = [m["arrived"] for m in mine]
check("at most one push every 2 s per session", all(b - a >= 1.9 for a, b in zip(times, times[1:])), times)

# Time per tool call with the daemon up.
ms = sorted(hook(A, dict(base, tool_name="Grep", tool_input={"pattern": "x"}))[1] for _ in range(30))
up = (statistics.median(ms), ms[int(len(ms) * 0.95) - 1])
check("hook is quick", up[0] < 60, up)

# Fail open: no daemon at all.
cold = os.path.join(WORK, "no-daemon")
os.makedirs(cold)
cold_env = dict(ENV, THINKTANK_DB=os.path.join(cold, "thinktank.db"))
runs = [hook(A, dict(base, tool_name="Grep", tool_input={"pattern": "x"}), cold_env) for _ in range(10)]
down = sorted(t for _, t in runs)
check("fails open with no daemon: exit 0, no output, no daemon started",
      all(p.returncode == 0 and p.stdout == "" and p.stderr == "" for p, _ in runs) and not os.path.exists(os.path.join(cold, "daemon.sock")), runs[0][0])
check("and no delay", statistics.median(down) < 60, down)

mcp.stdin.close()
mcp.wait(timeout=10)
subprocess.run([RUST, "stop"], env=ENV, capture_output=True)
time.sleep(0.5)
raw = b"".join(open(DB + ext, "rb").read() for ext in ("", "-wal") if os.path.exists(DB + ext))
check("no secret, command or prompt text stored", SECRET.encode() not in raw and b"private words" not in raw and b"curl" not in raw)
print(json.dumps({"hook_ms_daemon_up": {"p50": round(up[0], 1), "p95": round(up[1], 1)}, "hook_ms_no_daemon": {"p50": round(statistics.median(down), 1), "max": round(down[-1], 1)}}))
print(f"\n{len(fails)} failed" if fails else "\nall ok")
sys.exit(1 if fails else 0)
