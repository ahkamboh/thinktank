#!/usr/bin/env python3
"""Replay the newest 200 saves with the Rust edition on the NEW model and
compare each action with what the Node edition (MiniLM) did on the same
saves. Run on a copy that already has memories_vec2 filled.

  python3 -I replay_leaf.py <repo-root> <leaf-db-copy> <work-dir>
"""
import json, os, re, subprocess, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
REPO, BACKUP, WORK = sys.argv[1:4]
import parity_lib as par  # noqa: E402

rn, rs = par.copy_db("replayleaf-node"), par.copy_db("replayleaf-rust")
for db, out in ((rn, "saves_leaf_n.json"), (rs, "saves_leaf_r.json")):
    subprocess.run([par.NODE, "--no-warnings=ExperimentalWarning", os.path.join(par.HERE, "replay_prep.mjs"), REPO, db, "200", os.path.join(WORK, out)], check=True)
saves = json.load(open(os.path.join(WORK, "saves_leaf_n.json")))


def args_of(s):
    a = {"text": s["text"], "kind": s["kind"], "source": s["source"]}
    for k in ("project", "tool", "model"):
        if s.get(k):
            a[k] = s[k]
    return a


node = par.node_server(rn)
n = [node.call("memory_save", args_of(s))[0] for s in saves]
node.close()
rust = par.rust_server(rs, "leaf")
r = [rust.call("memory_save", args_of(s))[0] for s in saves]
rust.close()
par.rust_stop(rs)
act = lambda t: t[:1]
res = {"saves": len(saves), "same_action": sum(act(a) == act(b) for a, b in zip(n, r)),
       "node": {c: sum(act(t) == c for t in n) for c in "+=!N"}, "rust_leaf": {c: sum(act(t) == c for t in r) for c in "+=!N"}}
json.dump([(i, a[:160], b[:160]) for i, (a, b) in enumerate(zip(n, r)) if act(a) != act(b)], open(os.path.join(WORK, "replay_leaf_diffs.json"), "w"), indent=1)
json.dump(res, open(os.path.join(WORK, "replay_leaf.json"), "w"), indent=1)
print(json.dumps(res))
