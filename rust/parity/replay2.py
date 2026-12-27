#!/usr/bin/env python3
"""Replay that exercises dedupe, "adds information" and supersede, on two
copies of a database, through the Node and Rust MCP servers.

  python3 -I replay2.py <repo-root> <backup.db> <work-dir>

Saves, in order: 100 verbatim re-saves of existing memories (should merge),
50 re-saves with a new version number appended (should insert), and 30
synthetic contradiction pairs (the second should supersede the first).
Prints counts only.
"""
import json, os, random, sqlite3, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
REPO, BACKUP, WORK = sys.argv[1:4]
sys.argv = [sys.argv[0], REPO, BACKUP, WORK]
import parity_lib as par  # noqa: E402

con = sqlite3.connect(BACKUP)
rows = con.execute("SELECT id, text, kind, project, source, tool FROM memories WHERE status='active' AND length(text) BETWEEN 30 AND 400 ORDER BY id").fetchall()
con.close()
rng = random.Random(11)
picked = rng.sample(rows, 150)
saves = []
for (_, text, kind, project, source, tool) in picked[:100]:
    saves.append({"text": text, "kind": kind, "project": project, "source": source, "tool": tool})
for i, (_, text, kind, project, source, tool) in enumerate(picked[100:]):
    saves.append({"text": f"{text} (revision {i + 7}.{i + 3})", "kind": kind, "project": project, "source": source, "tool": tool})
subjects = ["the billing service", "the auth module", "the landing page", "the search worker", "the reports API", "the help widget", "the sync job", "the release train", "the dashboard", "the email sender"]
choices = [("Postgres", "MySQL"), ("pnpm", "npm"), ("Tailwind", "plain CSS"), ("JWT", "sessions"), ("Redis", "Memcached"), ("Vercel", "Netlify"), ("TypeScript", "JavaScript"), ("BullMQ", "cron jobs"), ("Stripe", "Paddle"), ("SQLite", "DynamoDB")]
for i in range(30):
    subj = subjects[i % 10]
    a, b = choices[(i * 3) % 10]
    saves.append({"text": f"For {subj} we use {a} for storage.", "kind": "decision", "project": "replay-e2e", "source": "claude-code", "tool": "claude-code"})
    saves.append({"text": f"For {subj} we use {b} for storage.", "kind": "decision", "project": "replay-e2e", "source": "claude-code", "tool": "cursor"})


def args_of(s):
    return {k: v for k, v in s.items() if v}


rn, rs = par.copy_db("replay2-node"), par.copy_db("replay2-rust")
node = par.node_server(rn)
n = [node.call("memory_save", args_of(s))[0] for s in saves]
n_stats = node.call("memory_stats", {})[0]
node.close()
rust = par.rust_server(rs, os.environ.get("REPLAY_SPACE", "minilm"))
r = [rust.call("memory_save", args_of(s))[0] for s in saves]
r_stats = rust.call("memory_stats", {})[0]
rust.close()
par.rust_stop(rs)

act = lambda t: t[:1]
res = {
    "saves": len(saves),
    "same_reply": sum(a == b for a, b in zip(n, r)),
    "same_action": sum(act(a) == act(b) for a, b in zip(n, r)),
    "node_actions": {c: sum(act(t) == c for t in n) for c in "+=!N"},
    "rust_actions": {c: sum(act(t) == c for t in r) for c in "+=!N"},
    "final_stats_identical": n_stats.split("\n")[1:] == r_stats.split("\n")[1:],
}
json.dump([(i, a, b) for i, (a, b) in enumerate(zip(n, r)) if a != b], open(os.path.join(WORK, "replay2_diffs.json"), "w"))
json.dump(res, open(os.path.join(WORK, "replay2_%s.json" % os.environ.get("REPLAY_SPACE", "minilm")), "w"), indent=1)
print(json.dumps(res, indent=1))
