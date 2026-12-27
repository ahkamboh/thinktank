#!/usr/bin/env python3
"""Parity harness: the Node edition and the Rust edition side by side on
COPIES of a thinktank database.

  python3 -I parity.py <repo-root> <backup.db> <work-dir> [--leaf]

Writes every intermediate file and parity.json to <work-dir>, which must be
outside the repository: queries and results come from real memories and stay
private. Only aggregate numbers go into rust/PARITY.md.

Steps:
  1. stats      memory_stats through both MCP servers must be identical.
  2. fts        FTS5 rows and bm25 scores for 50 queries must be identical.
  3. search     top-5 ids for the same 50 queries (MiniLM in both): identical,
                or different only where scores tie within 1e-6.
  4. mcp        full memory_search / memory_resume / memory_recent replies
                through both servers, compared as text.
  5. replay     the newest 200 saves removed from two copies and replayed
                through each server: same action and the same reply text.
  6. leaf       (--leaf) recall@5 of the new model against MiniLM on the 50
                labeled queries.
"""
import json
import os
import random
import re
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from parity_lib import REPO, BACKUP, WORK, LEAF, NODE, HERE, RUST, copy_db, node_server, rust_server, rust_stop  # noqa: E402
import sqlite3  # noqa: E402

STOP = set("a an the and or but is are was were be been being do does did to of in on at by for with from as it its this that these those what which who whom how why when where we you they he she our my your their should would could can will shall may might must have has had not no so if then than there here about into over use used uses using me us any all".split())


def make_queries(db, n=50):
    con = sqlite3.connect(db)
    rows = con.execute("SELECT id, text, project FROM memories WHERE status='active' AND length(text) BETWEEN 40 AND 600 ORDER BY id").fetchall()
    con.close()
    rng = random.Random(42)
    picked = rng.sample(rows, n)
    out = []
    for i, (mid, text, project) in enumerate(picked):
        words = [w for w in re.findall(r"[A-Za-z][A-Za-z0-9'-]{3,}", text) if w.lower() not in STOP]
        step = max(1, len(words) // 6)
        q = " ".join(words[::step][:6]) or text[:60]
        out.append({"q": q, "project": project if (i % 2 == 0 and project) else None, "label": mid})
    return out


def rank_node(db, qpath, out):
    subprocess.run([NODE, "--no-warnings=ExperimentalWarning", os.path.join(HERE, "node_rank.mjs"), REPO, db, qpath, out], check=True)
    return json.load(open(out))


def rank_rust(db, qpath, out, space="minilm"):
    env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
    env["THINKTANK_DB"] = db
    subprocess.run([RUST, "debug-rank", qpath, out, "--space", space], check=True, env=env)
    return json.load(open(out))


def compare_ranks(a, b, k=5):
    fts_same = 0
    fts_diff = []
    top_same = 0
    tie_only = 0
    real_diff = []
    for x, y in zip(a, b):
        fx = [(r["id"], round(r["score"], 9)) for r in x["fts"]]
        fy = [(r["id"], round(r["score"], 9)) for r in y["fts"]]
        if fx == fy:
            fts_same += 1
        else:
            fts_diff.append(x["q"][:30])
        ix = [h["id"] for h in x["hits"][:k]]
        iy = [h["id"] for h in y["hits"][:k]]
        if ix == iy:
            top_same += 1
            continue
        # Tie order: same set, and every swapped pair scores within 1e-6.
        sx = {h["id"]: h["score"] for h in x["hits"]}
        sy = {h["id"]: h["score"] for h in y["hits"]}
        if set(ix) == set(iy) and all(abs(sx[i] - sx[j]) < 1e-6 for i, j in zip(ix, iy) if i != j):
            tie_only += 1
        else:
            real_diff.append({"q": x["q"][:40], "node": ix, "rust": iy,
                              "node_scores": [round(sx.get(i, 0), 6) for i in ix],
                              "rust_scores": [round(sy.get(i, 0), 6) for i in iy]})
    return {"queries": len(a), "fts_identical": fts_same, "fts_diff": fts_diff,
            "top5_identical": top_same, "top5_tie_order_only": tie_only, "top5_different": real_diff}


def recall(ranks, queries, k=5):
    hit = sum(1 for r, q in zip(ranks, queries) if q["label"] in [h["id"] for h in r["hits"][:k]])
    return hit / len(queries)


def main():
    res = {}
    shared = copy_db("shared")
    queries = make_queries(shared)
    qpath = os.path.join(WORK, "queries.json")
    json.dump(queries, open(qpath, "w"))

    # 1 + 4: MCP-level comparisons (Node first, before Rust adds v2 tables).
    node = node_server(shared)
    n_stats = node.call("memory_stats", {})[0]
    n_search = [node.call("memory_search", {k: v for k, v in (("query", q["q"]), ("project", q["project"])) if v})[0] for q in queries]
    con = sqlite3.connect(shared)
    projects = [p for (p,) in con.execute("SELECT project FROM memories WHERE status='active' AND project IS NOT NULL GROUP BY project ORDER BY COUNT(*) DESC LIMIT 8")]
    con.close()
    projects += ["thinktank", "no-such-project-xyz"]
    n_resume = [node.call("memory_resume", {"project": p})[0] for p in projects] + [node.call("memory_resume", {})[0]]
    n_recent = [node.call("memory_recent", {"project": p, "limit": 15})[0] for p in projects[:4]] + [node.call("memory_recent", {})[0]]
    node.close()

    rust = rust_server(shared)
    r_stats = rust.call("memory_stats", {})[0]
    r_search = [rust.call("memory_search", {k: v for k, v in (("query", q["q"]), ("project", q["project"])) if v})[0] for q in queries]
    r_resume = [rust.call("memory_resume", {"project": p})[0] for p in projects] + [rust.call("memory_resume", {})[0]]
    r_recent = [rust.call("memory_recent", {"project": p, "limit": 15})[0] for p in projects[:4]] + [rust.call("memory_recent", {})[0]]
    rust.close()
    rust_stop(shared)

    res["stats_identical"] = n_stats == r_stats
    res["stats_node"] = re.sub(r"db: .*", "db: <copy>", n_stats)
    res["mcp_search_identical"] = sum(a == b for a, b in zip(n_search, r_search))
    res["mcp_resume_identical"] = sum(a == b for a, b in zip(n_resume, r_resume))
    res["mcp_recent_identical"] = sum(a == b for a, b in zip(n_recent, r_recent))
    res["mcp_counts"] = {"search": len(n_search), "resume": len(n_resume), "recent": len(n_recent)}
    diffs = [(i, a, b) for i, (a, b) in enumerate(zip(n_search, r_search)) if a != b]
    json.dump({"search_diffs": diffs, "resume_diffs": [(a, b) for a, b in zip(n_resume, r_resume) if a != b]},
              open(os.path.join(WORK, "mcp_diffs.json"), "w"))

    # 2 + 3: ranking and FTS
    nr = rank_node(shared, qpath, os.path.join(WORK, "rank_node.json"))
    rr = rank_rust(shared, qpath, os.path.join(WORK, "rank_rust.json"))
    res["rank"] = compare_ranks(nr, rr)
    res["recall5_node_minilm"] = recall(nr, queries)
    res["recall5_rust_minilm"] = recall(rr, queries)
    res["search_ms_node_median"] = sorted(x["ms"] for x in nr)[len(nr) // 2]
    res["search_ms_rust_median"] = sorted(x["ms"] for x in rr)[len(rr) // 2]

    # 5: replay of the newest 200 saves
    rn, rs = copy_db("replay-node"), copy_db("replay-rust")
    saves_path = os.path.join(WORK, "saves.json")
    subprocess.run([NODE, "--no-warnings=ExperimentalWarning", os.path.join(HERE, "replay_prep.mjs"), REPO, rn, "200", saves_path], check=True)
    subprocess.run([NODE, "--no-warnings=ExperimentalWarning", os.path.join(HERE, "replay_prep.mjs"), REPO, rs, "200", os.path.join(WORK, "saves2.json")], check=True)
    saves = json.load(open(saves_path))

    def args_of(s):
        a = {"text": s["text"], "kind": s["kind"], "source": s["source"]}
        for k in ("project", "tool", "model"):
            if s.get(k):
                a[k] = s[k]
        return a

    node = node_server(rn)
    n_rep = [node.call("memory_save", args_of(s))[0] for s in saves]
    n_rep_stats = node.call("memory_stats", {})[0]
    node.close()
    rust = rust_server(rs)
    r_rep = [rust.call("memory_save", args_of(s))[0] for s in saves]
    r_rep_stats = rust.call("memory_stats", {})[0]
    rust.close()
    rust_stop(rs)

    def action(t):
        return t[:1]

    res["replay"] = {
        "saves": len(saves),
        "same_reply": sum(a == b for a, b in zip(n_rep, r_rep)),
        "same_action": sum(action(a) == action(b) for a, b in zip(n_rep, r_rep)),
        "node_actions": {c: sum(action(t) == c for t in n_rep) for c in "+=!N"},
        "rust_actions": {c: sum(action(t) == c for t in r_rep) for c in "+=!N"},
        "final_stats_identical": re.sub(r"db: .*", "", n_rep_stats) == re.sub(r"db: .*", "", r_rep_stats),
    }
    json.dump([(i, a, b) for i, (a, b) in enumerate(zip(n_rep, r_rep)) if a != b], open(os.path.join(WORK, "replay_diffs.json"), "w"))

    if LEAF:
        leaf_db = copy_db("leaf")
        env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
        env["THINKTANK_DB"] = leaf_db
        t0 = time.time()
        subprocess.run([RUST, "backfill", "--space", "leaf"], check=True, env=env)
        res["leaf_backfill_s"] = round(time.time() - t0, 1)
        lr = rank_rust(leaf_db, qpath, os.path.join(WORK, "rank_leaf.json"), "leaf")
        res["recall5_rust_leaf"] = recall(lr, queries)
        res["search_ms_leaf_median"] = sorted(x["ms"] for x in lr)[len(lr) // 2]

    json.dump(res, open(os.path.join(WORK, "parity.json"), "w"), indent=1)
    print(json.dumps(res, indent=1))


main()
