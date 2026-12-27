#!/usr/bin/env python3
"""Load test: N simulated agents on one daemon, with a UI subscriber.

  python3 -I load_test.py <db-copy> [--agents 500] [--seconds 60] [--every 10]

Each agent holds a daemon link and posts status with progress and an ETA
every `--every` seconds (staggered), like a busy fleet. A UI connection is
subscribed to the push stream. Reports daemon resident memory and CPU, the
latency from an agent's post to its push reaching the UI (p50/p95), the
agents' own call latency, and the cost of cold board queries with all
agents live.
"""
import json
import os
import random
import socket
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.environ.get("THINKTANK_BIN") or os.path.join(HERE, "..", "bin", "thinktank")
DB = sys.argv[1]
assert not DB.endswith("/.thinktank/thinktank.db")
arg = lambda k, d: int(sys.argv[sys.argv.index(k) + 1]) if k in sys.argv else d
N, SECS, EVERY = arg("--agents", 500), arg("--seconds", 60), arg("--every", 10)
SOCK = os.path.join(os.path.dirname(DB), "daemon.sock")
ENV = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
ENV.update({"THINKTANK_DB": DB, "THINKTANK_IDLE_EXIT_SECS": "60"})


class Link:
    def __init__(self, role=None):
        self.s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.s.connect(SOCK)
        self.r, self.w = self.s.makefile("r"), self.s.makefile("w")
        self.n = 0
        h = {"op": "hello", "id": 0}
        if role:
            h["role"] = role
        self.send(h)
        json.loads(self.r.readline())

    def send(self, o):
        self.w.write(json.dumps(o) + "\n")
        self.w.flush()

    def req(self, op, **a):
        self.n += 1
        self.send({"op": op, "id": self.n, **a})
        while True:
            m = json.loads(self.r.readline())
            if m.get("id") == self.n:
                return m


subprocess.run([RUST, "stop"], env=ENV, capture_output=True)
time.sleep(0.5)
subprocess.run([RUST, "call", "memory_stats", "{}"], env=ENV, capture_output=True, check=True)
status = lambda: json.loads(subprocess.run([RUST, "status"], env=ENV, capture_output=True, text=True).stdout)
pid = status()["pid"]


def cpu_secs():
    out = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    m, s = out.split(":")
    return int(m) * 60 + float(s)


projects = [f"sim-project-{i}" for i in range(12)]
sent = {}  # session -> time of its last post
lock = threading.Lock()
lat_push, lat_call = [], []
stop = threading.Event()

ui = Link("ui")
sub = Link("ui")
sub.req("ui.subscribe", topics=["task", "now", "summary"])


def listen():
    while not stop.is_set():
        line = sub.r.readline()
        if not line:
            return
        m = json.loads(line)
        if m.get("push") == "task.update":
            owner = (m["data"].get("owner") or {}).get("session")
            with lock:
                t = sent.pop(owner, None)
            if t:
                lat_push.append((time.perf_counter() - t) * 1000)


threading.Thread(target=listen, daemon=True).start()


def agent(i):
    try:
        l = Link()
    except OSError:
        return
    sess = f"local_sim{i:04d}"
    parent = f"local_sim{(i // 10) * 10:04d}" if i % 10 else None
    l.req("ident", ident={"agent": "claude-code", "session": sess, "app": "sim", "parent": parent})
    time.sleep(random.random() * EVERY)
    progress = random.randint(0, 40)
    while not stop.is_set():
        progress = min(99, progress + random.randint(1, 6))
        t0 = time.perf_counter()
        with lock:
            sent[sess] = t0
        r = l.req("call", tool="brain_post", args={"kind": "status", "text": f"step {progress}", "title": f"sim task {i}",
                                                     "progress": progress, "eta": f"{random.randint(5, 120)}m", "project": projects[i % 12]})
        lat_call.append((time.perf_counter() - t0) * 1000)
        if not r.get("ok"):
            print("agent error", r)
        stop.wait(EVERY)


rss0 = status()["rss_bytes"]
threads = [threading.Thread(target=agent, args=(i,), daemon=True) for i in range(N)]
t_start = time.perf_counter()
for t in threads:
    t.start()
time.sleep(min(15, SECS / 3))
cpu0, w0 = cpu_secs(), time.perf_counter()
time.sleep(max(5, SECS - min(15, SECS / 3)))
cpu1, w1 = cpu_secs(), time.perf_counter()
st = status()
board = {}
for op, a in [("ui.summary", {}), ("ui.projects", {}), ("ui.room", {"project": projects[0], "limit": 200}), ("ui.tasks", {"limit": 200}), ("ui.approvals", {})]:
    t0 = time.perf_counter()
    r = ui.req(op, **a)
    board[op] = {"ms": round((time.perf_counter() - t0) * 1000, 1), "bytes": len(json.dumps(r))}
summary = ui.req("ui.summary")["data"]
stop.set()


def pct(xs, p):
    xs = sorted(xs)
    return round(xs[min(len(xs) - 1, int((len(xs) - 1) * p))], 1) if xs else None


res = {
    "agents": N, "post_every_s": EVERY, "measured_s": round(w1 - w0, 1),
    "daemon_rss_mb_before": round(rss0 / 1048576, 1), "daemon_rss_mb_loaded": round(st["rss_bytes"] / 1048576, 1),
    "daemon_cpu_pct": round((cpu1 - cpu0) / (w1 - w0) * 100, 1),
    "posts": len(lat_call), "post_latency_ms": {"p50": pct(lat_call, 0.5), "p95": pct(lat_call, 0.95)},
    "push_latency_ms": {"n": len(lat_push), "p50": pct(lat_push, 0.5), "p95": pct(lat_push, 0.95)},
    "board_queries": board,
    "summary_counts": {k: summary[k] for k in ("working", "needs", "stuck", "idle")},
}
print(json.dumps(res, indent=1))
subprocess.run([RUST, "stop"], env=ENV, capture_output=True)
