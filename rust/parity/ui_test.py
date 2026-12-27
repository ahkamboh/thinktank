#!/usr/bin/env python3
"""Test the daemon's read-only UI API on a database copy.

  python3 -I ui_test.py <db-copy> [--project p]

- every ui.* op answers with the agreed top-level fields;
- a ui connection refuses every write op (and the database is unchanged);
- a push reaches a subscribed ui connection after an agent's change, with
  its latency measured.
"""
import json
import os
import socket
import sqlite3
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.environ.get("THINKTANK_BIN") or os.path.join(HERE, "..", "bin", "thinktank")
DB = sys.argv[1]
PROJECT = sys.argv[sys.argv.index("--project") + 1] if "--project" in sys.argv else "demo"
assert not DB.endswith("/.thinktank/thinktank.db")
SOCK = os.path.join(os.path.dirname(DB), "daemon.sock")
ENV = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
ENV["THINKTANK_DB"] = DB
ENV["THINKTANK_IDLE_EXIT_SECS"] = "30"
fails = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f"  -> {str(detail)[:300]}"))
    if not ok:
        fails.append(name)


class Conn:
    def __init__(self, role=None):
        self.s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.s.connect(SOCK)
        self.r = self.s.makefile("r")
        self.w = self.s.makefile("w")
        self.n = 0
        hello = {"op": "hello", "id": 0}
        if role:
            hello["role"] = role
        self.w.write(json.dumps(hello) + "\n")
        self.w.flush()
        self.hello = json.loads(self.r.readline())

    def req(self, op, **args):
        self.n += 1
        self.w.write(json.dumps({"op": op, "id": self.n, **args}) + "\n")
        self.w.flush()
        while True:
            m = json.loads(self.r.readline())
            if m.get("id") == self.n:
                return m


# Start a daemon for the copy (through one CLI call).
subprocess.run([RUST, "call", "memory_stats", "{}"], env=ENV, capture_output=True, check=True)
con = sqlite3.connect(DB)
before = con.execute("SELECT (SELECT COUNT(*) FROM memories), (SELECT COUNT(*) FROM items), (SELECT COUNT(*) FROM events)").fetchone()
con.close()

ui = Conn("ui")
check("ui hello", ui.hello.get("ok") and ui.hello.get("role") == "ui", ui.hello)
shapes = {
    "ui.summary": ({}, ["working", "needs", "stuck", "idle", "done_today", "planned_today", "top", "projects", "updated_ms"]),
    "ui.projects": ({}, ["projects", "attention"]),
    "ui.room": ({"project": PROJECT, "states": ["working", "needs", "stuck"], "limit": 50}, ["project", "counts", "agents", "idle_count", "next", "next_cursor"]),
    "ui.tasks": ({"limit": 50}, ["tasks", "total"]),
    "ui.timeline": ({"from_ms": 0, "to_ms": int(time.time() * 1000) + 86400000}, ["lanes"]),
    "ui.approvals": ({"project": PROJECT, "per_status": 6}, ["flags", "totals", "lanes", "today"]),
    "ui.decision": ({"item": "D1"}, ["decision", "steps_done", "events", "linked"]),
    "ui.accounts": ({}, ["apps"]),
    "ui.search": ({"q": "release", "limit": 10}, ["memories", "decisions", "took_ms"]),
}
timings = {}
for op, (args, keys) in shapes.items():
    t0 = time.perf_counter()
    r = ui.req(op, **args)
    timings[op] = round((time.perf_counter() - t0) * 1000, 1)
    ok = r.get("ok") and all(k in r.get("data", {}) for k in keys)
    check(f"{op} answers", ok, r)

# ui.approvals: lanes picked by status, an areas filter, and each item's status date.
ALL = ["suggested", "approved", "declined", "superseded", "building", "in_release", "live", "verified", "parked"]
d = ui.req("ui.approvals", per_status=50)["data"]
check("approvals keeps its four lanes by default", sorted(d["lanes"]) == sorted(["suggested", "approved", "building", "in_release"]), list(d["lanes"]))
r = ui.req("ui.approvals", statuses=["verified", "live"], per_status=50)
lv = r.get("data", {}).get("lanes", {})
done = [x for s in lv for x in lv[s]]
check("approvals lists live and verified lanes", r.get("ok") and list(lv) == ["live", "verified"] and all(x["status"] == s for s in lv for x in lv[s]), r)
check("lane items carry release and status date", all("release" in x and isinstance(x.get("status_ms"), int) for x in done + [x for s in d["lanes"] for x in d["lanes"][s]]), done[:2])
con = sqlite3.connect(DB)
areas = [a for (a,) in con.execute("SELECT area FROM items WHERE kind = 'decision' AND area IS NOT NULL GROUP BY area ORDER BY COUNT(*) DESC LIMIT 2")]
want = dict(con.execute(f"SELECT status, COUNT(*) FROM items WHERE kind = 'decision' AND area IN ({','.join('?' * len(areas))}) GROUP BY status", areas)) if areas else {}
con.close()
if areas:
    r = ui.req("ui.approvals", statuses=ALL, areas=areas, per_status=50)
    got = r.get("data", {})
    lane_items = [x for s in got.get("lanes", {}) for x in got["lanes"][s]]
    check("areas filter keeps only those areas", r.get("ok") and lane_items and all(x["area"] in areas for x in lane_items), r)
    check("areas filter counts match the table", {k: v for k, v in got.get("totals", {}).items() if v} == want, (got.get("totals"), want))
else:
    check("areas filter (this copy has no areas)", False, "use a copy with decision areas")
r = ui.req("ui.approvals", statuses=["shipped"])
check("approvals refuses an unknown status", r.get("ok") is False and "unknown status" in str(r.get("error")), r)
check("status allowed", ui.req("status").get("ok"), "")
for op, extra in [("call", {"tool": "memory_save", "args": {"text": "ui must not write"}}), ("call", {"tool": "item_update", "args": {"id": "D1", "status": "verified"}}),
                  ("ident", {"ident": {"session": "x"}}), ("warm", {}), ("shutdown", {}), ("ui.write", {}), ("memory_save", {})]:
    r = ui.req(op, **extra)
    check(f"ui refuses {op}{'/' + extra.get('tool', '') if extra.get('tool') else ''}", r.get("ok") is False and r.get("error") in ("read-only", "unknown op ui.write"), r)
con = sqlite3.connect(DB)
after = con.execute("SELECT (SELECT COUNT(*) FROM memories), (SELECT COUNT(*) FROM items), (SELECT COUNT(*) FROM events)").fetchone()
con.close()
check("database unchanged by the ui connection", before == after, (before, after))

# Push: subscribe, then an agent changes an item.
pusher = Conn("ui")
pusher.req("ui.subscribe", topics=["task", "decision", "now", "summary"])
got = {}


def listen():
    while True:
        line = pusher.r.readline()
        if not line:
            return
        m = json.loads(line)
        if m.get("push") == "decision.status" and m["data"].get("id") == "D1" and "t" not in got:
            got["t"] = time.perf_counter()
            got["m"] = m


th = threading.Thread(target=listen, daemon=True)
th.start()
agent = Conn()
agent.req("ident", ident={"agent": "claude-code", "session": "local_uitest", "app": "ui-test"})
t0 = time.perf_counter()
r = agent.req("call", tool="item_update", args={"id": "D1", "progress": 55, "now_doing": "ui push test"})
check("agent can still write", r.get("ok"), r)
for _ in range(40):
    if "t" in got:
        break
    time.sleep(0.05)
check("push arrives", "t" in got, got)
if "t" in got:
    timings["push_latency_ms"] = round((got["t"] - t0) * 1000, 1)
    check("push within 1 s", got["t"] - t0 < 1.0, timings["push_latency_ms"])
print(json.dumps(timings))
subprocess.run([RUST, "stop"], env=ENV, capture_output=True)
print(f"\n{len(fails)} failed" if fails else "\nall passed")
sys.exit(1 if fails else 0)
