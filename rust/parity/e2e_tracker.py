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
RUST = os.path.join(HERE, "..", "bin", "thinktank")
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

t, _ = a.call("decision_suggest", {"title": "Add SMS opt-in to the signup form", "project": "e2e"})
check("suggest returns D1", t.startswith("+ D1 [suggested]"), t)
t, _ = a.call("decision_set_status", {"id": "D1", "status": "declined"})
check("decline needs a reason", "needs a reason" in t, t)
t, _ = a.call("decision_set_status", {"id": "D1", "status": "declined", "reason": "SMS costs too much; dropped 21 Dec"})
check("declined", t.startswith("~ D1 suggested -> declined"), t)
t, _ = b.call("decision_suggest", {"title": "Add an SMS opt-in checkbox at signup", "project": "e2e"})
check("re-proposal warns", "Heads up: this looks like D1" in t, t)

t, _ = a.call("decision_suggest", {"title": "Ship the payouts page redesign", "project": "e2e", "status": "approved", "decided_by": "Ali", "idempotency_key": "k-1"})
t2, _ = a.call("decision_suggest", {"title": "Ship the payouts page redesign", "project": "e2e", "status": "approved", "decided_by": "Ali", "idempotency_key": "k-1"})
check("idempotent suggest", t == t2 and t.startswith("+ D3 [approved]"), (t, t2))
t, _ = b.call("decision_set_status", {"id": "D3", "status": "building"})
check("building", "approved -> building" in t, t)
t, _ = a.call("decision_list", {"project": "e2e"})
check("open list has D3 with owner", "D3 [building" in t and "owner local_bb" in t, t)
t, _ = a.call("decision_list", {"project": "e2e", "status": "declined"})
check("declined list", "D1 [declined" in t and "SMS costs" in t, t)

t, _ = b.call("brain_post", {"kind": "status", "text": "building D3 payouts page", "project": "e2e"})
check("status post", t.startswith("= status:"), t)
t, _ = b.call("brain_post", {"kind": "ask", "text": "Which colour for the paid badge?", "project": "e2e"})
check("ask post", t.startswith("+ ask N"), t)
ask_id = t.split()[2].rstrip(":")
t, _ = a.call("brain_now", {"project": "e2e"})
check("board shows the other session", "building D3 payouts page" in t and "Which colour" in t, t)

t, _ = a.call("memory_resume", {"project": "e2e"})
check("resume shows tracker first", t.startswith("Open approvals") or t.startswith("Needs attention"), t[:200])
check("resume lists declined idea", "Declined, do not propose again:" in t and "SMS" in t, t)
check("resume shows the live board", "Live board:" in t and "building D3" in t, t)
check("resume still ends with memory", 'Known memory for "e2e":' in t, t)

t, _ = a.call("brain_post", {"kind": "answer", "ref": ask_id, "text": "green", "project": "e2e"})
check("answer closes ask", "answered" in t, t)

t, _ = a.call("memory_save", {"text": "We use pnpm for every Node package, never npm.", "project": "e2e", "tool": "claude-code"})
check("save inserts", t.startswith("+ remembered: - [decision]"), t)
t, _ = b.call("memory_save", {"text": "We use pnpm for every Node package, never npm.", "project": "e2e", "tool": "cursor"})
check("same save dedupes", t.startswith("= already knew this") and "(via claude-code, cursor) x2" in t, t)
t, _ = a.call("memory_save", {"text": "D3 is live on production since 17:40, verified on the payouts page.", "project": "e2e"})
check("auto-live from save", "D3 building -> live" in t, t)
t, _ = a.call("memory_save", {"text": "the token is sk-ant-REDACTEDREDACTEDREDACTED12 for the e2e bot", "project": "e2e"})
check("secret redacted on save", "sk-ant-" not in t and "[REDACTED:apikey]" in t, t)
t, _ = a.call("memory_search", {"query": "which package manager", "project": "e2e", "format": "json"})
j = json.loads(t)
check("json search", j["results"] and "pnpm" in j["results"][0]["text"], t[:200])
t, err = a.call("memory_search", {})
check("validation error like zod", err and "Invalid arguments for tool memory_search" in t, t)

a.close()
b.close()
con = sqlite3.connect(DB)
types = dict(con.execute("SELECT type, COUNT(*) FROM events GROUP BY type").fetchall())
check("events logged", types.get("decision.create", 0) >= 3 and types.get("decision.status", 0) >= 3 and types.get("memory.insert", 0) >= 2, types)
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
