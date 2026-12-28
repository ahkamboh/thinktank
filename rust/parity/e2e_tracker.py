#!/usr/bin/env python3
"""End-to-end test of the v2 tools on a scratch database (never a real one).

  python3 -I e2e_tracker.py <scratch-dir>

Two MCP clients (two "sessions") talk to one daemon. Checks the decision
lifecycle, the declined-idea warning, the live board, idempotent writes,
the append-only event log, the auto-live save and the resume block.
"""
import json
import os
import shutil
import sqlite3
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.environ.get("THINKTANK_BIN") or os.path.join(HERE, "..", "bin", "thinktank")
WORK = sys.argv[1]
assert "thinktank" in WORK and not WORK.endswith(".thinktank")
if os.path.exists(WORK):
    shutil.rmtree(WORK)
os.makedirs(WORK)
DB = os.path.join(WORK, "thinktank.db")
fails = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f"  -> {detail}"))
    if not ok:
        fails.append(name)


class Mcp:
    def __init__(self, session):
        env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
        env.update({"THINKTANK_DB": DB, "THINKTANK_EMBED": "minilm", "THINKTANK_IDLE_EXIT_SECS": "20",
                    "CLAUDECODE": "1", "CLAUDE_CODE_HOST_SESSION_ID": session})
        self.p = subprocess.Popen([RUST, "serve"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, text=True)
        self.n = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "e2e"}})

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())

    def call(self, tool, args):
        r = self.rpc("tools/call", {"name": tool, "arguments": args})["result"]
        return r["content"][0]["text"], bool(r.get("isError"))

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=10)


a = Mcp("local_aaaaaaaa-e2e")
b = Mcp("local_bbbbbbbb-e2e")

tools = [t["name"] for t in a.rpc("tools/list", {})["result"]["tools"]]
check("tools listed", tools[:5] == ["memory_resume", "memory_search", "memory_save", "memory_recent", "memory_stats"] and "decision_suggest" in tools, tools)

t, err = a.call("memory_resume", {"project": "e2e"})
check("empty resume is v1's text", t == 'Known memory for "e2e":\nNo matching memories yet.', t)

t, _ = a.call("decision_suggest", {"title": "Add a newsletter popup to the home page", "project": "e2e"})
check("suggest returns D1", t.startswith("+ D1 [suggested]"), t)
t, _ = a.call("decision_set_status", {"id": "D1", "status": "declined"})
check("decline needs a reason", "needs a reason" in t, t)
t, _ = a.call("decision_set_status", {"id": "D1", "status": "declined", "reason": "popups annoy readers; dropped in review"})
check("declined", t.startswith("~ D1 suggested -> declined"), t)
t, _ = b.call("decision_suggest", {"title": "Show a newsletter signup popup on the home page", "project": "e2e"})
check("re-proposal warns", "Heads up: this looks like D1" in t, t)

t, _ = a.call("decision_suggest", {"title": "Ship the settings page redesign", "project": "e2e", "status": "approved", "decided_by": "owner", "idempotency_key": "k-1"})
t2, _ = a.call("decision_suggest", {"title": "Ship the settings page redesign", "project": "e2e", "status": "approved", "decided_by": "owner", "idempotency_key": "k-1"})
check("idempotent suggest", t == t2 and t.startswith("+ D3 [approved]"), (t, t2))
t, _ = b.call("decision_set_status", {"id": "D3", "status": "building"})
check("building", "approved -> building" in t, t)
t, _ = a.call("decision_list", {"project": "e2e"})
check("open list has D3 with owner", "D3 [building" in t and "owner local_bb" in t, t)
t, _ = a.call("decision_list", {"project": "e2e", "status": "declined"})
check("declined list", "D1 [declined" in t and "popups annoy" in t, t)

t, _ = b.call("brain_post", {"kind": "status", "text": "building D3 settings page", "project": "e2e"})
check("status post", t.startswith("= status:"), t)
t, _ = b.call("brain_post", {"kind": "ask", "text": "Which colour for the paid badge?", "project": "e2e"})
check("ask post", t.startswith("+ ask N"), t)
ask_id = t.split()[2].rstrip(":")
t, _ = a.call("brain_now", {"project": "e2e"})
check("board shows the other session", "building D3 settings page" in t and "Which colour" in t, t)

t, _ = a.call("memory_resume", {"project": "e2e"})
check("resume shows tracker first", t.startswith("Open approvals") or t.startswith("Needs attention"), t[:200])
check("resume lists declined idea", "Declined, do not propose again:" in t and "newsletter" in t, t)
check("resume shows the live board", "Live board:" in t and "building D3" in t, t)
check("resume still ends with memory", 'Known memory for "e2e":' in t, t)

t, _ = a.call("brain_post", {"kind": "answer", "ref": ask_id, "text": "green", "project": "e2e"})
check("answer closes ask", "answered" in t, t)

t, _ = a.call("memory_save", {"text": "We use pnpm for every Node package, never npm.", "project": "e2e", "tool": "claude-code"})
check("save inserts", t.startswith("+ remembered: - [decision]"), t)
t, _ = b.call("memory_save", {"text": "We use pnpm for every Node package, never npm.", "project": "e2e", "tool": "cursor"})
check("same save dedupes", t.startswith("= already knew this") and "(via claude-code, cursor) x2" in t, t)
t, _ = a.call("memory_save", {"text": "D3 is live on production since 17:40, verified on the settings page.", "project": "e2e"})
check("no auto-live without a release sha", "-> live" not in t, t)
t, _ = a.call("memory_save", {"text": "D3 is live on production since 17:40 in release 4f2a9c1, verified on the settings page.", "project": "e2e"})
check("auto-live from save", "D3 building -> live" in t, t)
t, _ = a.call("memory_save", {"text": "the token is sk-ant-REDACTEDREDACTEDREDACTED12 for the e2e bot", "project": "e2e"})
check("secret redacted on save", "sk-ant-" not in t and "[REDACTED:apikey]" in t, t)
t, _ = a.call("memory_search", {"query": "which package manager", "project": "e2e", "format": "json"})
j = json.loads(t)
check("json search", j["results"] and "pnpm" in j["results"][0]["text"], t[:200])
t, err = a.call("memory_search", {})
check("validation error like zod", err and "Invalid arguments for tool memory_search" in t, t)

# Asks, tasks, progress and ETA
t, _ = a.call("item_add", {"kind": "ask", "title": "Sam: can users export their notes?", "project": "e2e", "from": "Sam", "source": "slack", "owner": "user"})
check("ask created", t.startswith("+ A") and "[open]" in t, t)
ask_short = t.split()[1]
t, _ = b.call("brain_post", {"kind": "status", "text": "wiring the notes export", "title": "Notes export", "progress": 20, "eta": "2h", "project": "e2e"})
check("status with progress tracks a task", "+ T" in t and "[working]" in t, t)
task_short = [w for w in t.split() if w.startswith("T") and w[1:].isdigit()][0]
t, _ = b.call("item_update", {"id": task_short, "progress": 60, "eta": "30m", "eta_reason": "API was ready early"})
check("progress and ETA update", "60%" in t and "ETA in" in t, t)
t, _ = b.call("item_update", {"id": task_short, "eta": "2026-01-01T00:00Z", "eta_reason": "test a late item"})
t, _ = a.call("item_list", {"owner": "user"})
check("assigned to the user", ask_short in t and "Sam" in t, t)
t, _ = a.call("memory_resume", {"project": "e2e"})
check("resume flags the late task", "past its ETA" in t, t[:400])
check("resume shows open asks and tasks", "Open asks:" in t and "In progress:" in t, t[:600])
t, _ = a.call("item_update", {"id": ask_short, "status": "answered", "evidence": "replied in Slack"})
check("ask answered", "open -> answered" in t, t)
t, err = a.call("item_update", {"id": ask_short, "status": "building"})
check("wrong status for kind is refused", "not a ask status" in t, t)
t, _ = b.call("brain_post", {"kind": "status", "text": "done", "progress": 100})
check("progress 100 finishes the task", "-> done" in t, t)

a.close()
b.close()

# Importer: idempotent by row id, updates changed rows.
sample = os.path.join(HERE, "sample-tracker.jsonl")
rows = [json.loads(l) for l in open(sample) if l.strip()]
jl = os.path.join(WORK, "tracker.jsonl")
open(jl, "w").write("\n".join(json.dumps(r) for r in rows) + "\n")
env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
env["THINKTANK_DB"] = DB
imp = lambda: json.loads(subprocess.run([RUST, "import-tracker", jl, "--project", "demo-e2e", "--user", "user"], env=env, capture_output=True, text=True).stdout)
r1 = imp()
r2 = imp()
check("import creates rows", r1["created"] == 3, r1)
check("re-import is a no-op", r2["created"] == 0 and r2["unchanged"] == 3, r2)
out = subprocess.run([RUST, "backfill", "--items"], env=env, capture_output=True, text=True).stdout
con = sqlite3.connect(DB)
missing = con.execute("SELECT COUNT(*) FROM items WHERE kind = 'decision' AND ext_id IS NOT NULL AND embedding IS NULL").fetchone()[0]
con.close()
check("imported decisions get embeddings", "embedded" in out and missing == 0, (out, missing))
rows[1]["status"] = "live"
open(jl, "w").write("\n".join(json.dumps(r) for r in rows) + "\n")
r3 = imp()
check("changed row updates in place", r3["updated"] == 1 and r3["created"] == 0, r3)

con = sqlite3.connect(DB)
it = dict(con.execute("SELECT ext_id, status FROM items WHERE ext_id LIKE 'tracker:%'").fetchall())
check("tracker statuses mapped", it == {"tracker:L1": "superseded", "tracker:L2": "live", "tracker:Q1": "open"}, it)
link = con.execute("SELECT a.superseded_by = b.id FROM items a, items b WHERE a.ext_id = 'tracker:L1' AND b.ext_id = 'tracker:L2'").fetchone()[0]
check("superseded-by link kept", link == 1, link)
owner = con.execute("SELECT owner, kind, from_who FROM items WHERE ext_id = 'tracker:Q1'").fetchone()
check("ask assigned to the user", owner == ("user", "ask", "Riley"), owner)
eta_events = con.execute("SELECT COUNT(*) FROM events WHERE type = 'item.eta'").fetchone()[0]
check("ETA moves in the log (first ETA is in item.create)", eta_events == 2, eta_events)
types = dict(con.execute("SELECT type, COUNT(*) FROM events GROUP BY type").fetchall())
check("events logged", types.get("item.create", 0) >= 3 and types.get("item.status", 0) >= 3 and types.get("memory.insert", 0) >= 2, types)
lineage = con.execute("SELECT COUNT(*) FROM events WHERE session LIKE 'local_%' AND agent = 'claude-code'").fetchone()[0]
check("events carry lineage", lineage > 5, lineage)
try:
    con.execute("UPDATE events SET type = 'x'")
    con.commit()
    check("events are append-only", False, "update succeeded")
except sqlite3.DatabaseError as e:
    check("events are append-only", "append-only" in str(e), e)
secrets = con.execute("SELECT COUNT(*) FROM events WHERE payload LIKE '%sk-ant-%'").fetchone()[0] + con.execute("SELECT COUNT(*) FROM memories WHERE text LIKE '%sk-ant-%'").fetchone()[0]
check("no secret stored anywhere", secrets == 0, secrets)
con.close()
env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
env["THINKTANK_DB"] = DB
subprocess.run([RUST, "stop"], env=env, capture_output=True)
print(f"\n{len(fails)} failed" if fails else "\nall passed")
sys.exit(1 if fails else 0)
