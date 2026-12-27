#!/usr/bin/env python3
"""Put demo agents on a running daemon's board (for recordings and UI work).

  python3 -I demo_agents.py <db-copy> [--agents 40] [--projects a,b,c] [--seconds 120] [--every 5]

Each agent is a named session (some are sub-agents of others) posting status
with a task title, progress, an ETA and a state through the normal agent
path (brain_post), so the board, tasks, timeline and push stream fill with
realistic activity. A few agents need the user or get blocked, ETAs move
with a reason, tasks finish and new ones start. Uses the daemon that is
already running for <db-copy> and never stops it.
"""
import json
import os
import random
import socket
import sys
import threading
import time

DB = sys.argv[1]
assert not DB.endswith("/.thinktank/thinktank.db"), "use a copy, not the live database"
arg = lambda k, d: sys.argv[sys.argv.index(k) + 1] if k in sys.argv else d
N, SECS, EVERY = int(arg("--agents", "40")), int(arg("--seconds", "120")), float(arg("--every", "5"))
PROJECTS = arg("--projects", "web-app,mobile-app,data-pipeline,docs-site").split(",")
SOCK = os.path.join(os.path.dirname(DB), "daemon.sock")
TASKS = ["Settings page redesign", "Search ranking fix", "Nightly export job", "Login rate limit", "Billing webhook retries",
         "Docs: getting started", "Mobile push notifications", "Dashboard charts", "CSV import", "Onboarding emails",
         "Cache warm-up", "Error page copy", "Audit log viewer", "Dark mode", "API pagination"]


class Link:
    def __init__(self):
        self.s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.s.connect(SOCK)
        self.r, self.w = self.s.makefile("r"), self.s.makefile("w")
        self.n = 0
        self.req("hello")

    def req(self, op, **a):
        self.n += 1
        self.w.write(json.dumps({"op": op, "id": self.n, **a}) + "\n")
        self.w.flush()
        while True:
            m = json.loads(self.r.readline())
            if m.get("id") == self.n:
                return m

    def call(self, tool, args):
        return self.req("call", tool=tool, args=args)


stop = threading.Event()


def agent(i):
    rng = random.Random(i)
    link = Link()
    sess = f"local_demo{i:03d}"
    lead = (i // 4) * 4
    parent = f"local_demo{lead:03d}" if i != lead else None
    project = PROJECTS[(i // 4) % len(PROJECTS)]
    link.req("ident", ident={"agent": "claude-code", "session": sess, "app": "demo", "parent": parent})
    title, progress, eta_min = rng.choice(TASKS), rng.randint(0, 30), rng.randint(20, 180)
    time.sleep(rng.random() * EVERY)
    while not stop.is_set():
        state = "working"
        r = rng.random()
        if r < 0.05:
            state = "needs"
        elif r < 0.09:
            state = "blocked"
        progress = min(100, progress + rng.randint(2, 9)) if state == "working" else progress
        args = {"kind": "status", "text": f"{title}: step {progress // 10}", "title": title, "progress": progress,
                "state": state, "project": project}
        if rng.random() < 0.15:
            eta_min += rng.choice([-20, 15, 30, 45])
            args["eta"] = f"{max(5, eta_min)}m"
            args["eta_reason"] = rng.choice(["review took longer", "found a shortcut", "waiting on CI", "scope grew"])
        elif progress < 15:
            args["eta"] = f"{eta_min}m"
        link.call("brain_post", args)
        if progress >= 100:
            title, progress, eta_min = rng.choice(TASKS), 0, rng.randint(20, 180)
        stop.wait(EVERY)


link = Link()
link.req("ident", ident={"agent": "claude-code", "session": "local_demo-asks", "app": "demo"})
for who, what in [("Sam", "Can we export notes as Markdown?"), ("Riley", "March usage numbers for the report"), ("Jo", "Is the API rate limit per key or per account?")]:
    link.call("item_add", {"kind": "ask", "title": f"{who}: {what}", "from": who, "source": "slack", "owner": "user", "project": PROJECTS[0]})
threads = [threading.Thread(target=agent, args=(i,), daemon=True) for i in range(N)]
for t in threads:
    t.start()
print(f"{N} demo agents posting every {EVERY}s on {SOCK} for {SECS}s", flush=True)
time.sleep(SECS)
stop.set()
print("done", flush=True)
