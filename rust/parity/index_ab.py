#!/usr/bin/env python3
"""A/B of memory_search between two v2 builds on copies of one database:
the same queries, both models, results compared id by id and score by score,
plus search quality on queries that carry the memory they were written for.

  python3 -I index_ab.py <base-db> <queries.json> [more.json] --old BIN --new BIN --out DIR

queries: [{"q": text, "project": name or null, "label": memory id (optional)}]
Never point it at the live database; it works on copies under --out.
"""
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time

args = sys.argv[1:]


def opt(name):
    i = args.index(name)
    v = args[i + 1]
    del args[i:i + 2]
    return v


OLD, NEW, OUT = opt("--old"), opt("--new"), opt("--out")
BASE, QFILES = args[0], args[1:]
LIVE = os.path.realpath(os.path.expanduser("~/.thinktank/thinktank.db"))
assert os.path.realpath(BASE) != LIVE, "never the live database"
assert not os.path.realpath(OUT).startswith(os.path.dirname(LIVE)), "write the copies outside ~/.thinktank"
QUERIES = [q for f in QFILES for q in json.load(open(f))]


class Serve:
    def __init__(self, binary, db, space):
        self.env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
        self.env.update({"THINKTANK_DB": db, "THINKTANK_EMBED": space, "THINKTANK_IDLE_EXIT_SECS": "30"})
        self.binary = binary
        self.p = subprocess.Popen([binary, "serve"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=self.env, text=True)
        self.n = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "index-ab", "version": "1"}})

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())

    def search(self, q):
        a = {"query": q["q"], "format": "json"}
        if q.get("project"):
            a["project"] = q["project"]
        r = self.rpc("tools/call", {"name": "memory_search", "arguments": a})["result"]
        return json.loads(r["content"][0]["text"])

    def status(self):
        r = subprocess.run([self.binary, "status"], env=self.env, capture_output=True, text=True)
        try:
            return json.loads(r.stdout)
        except ValueError:
            return {}

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=10)
        subprocess.run([self.binary, "stop"], env=self.env, capture_output=True)


def quality(results):
    n, r1, r5, r10, rr = 0, 0, 0, 0, 0.0
    for q, res in zip(QUERIES, results):
        if q.get("label") is None:
            continue
        n += 1
        ids = [x["id"] for x in res["results"]]
        if q["label"] in ids:
            rank = ids.index(q["label"]) + 1
            r1 += rank == 1
            r5 += rank <= 5
            r10 += rank <= 10
            rr += 1 / rank
    return {"n": n, "at1": r1, "at5": r5, "at10": r10, "mrr": round(rr / n, 3) if n else None}


out = {}
for space in ("minilm", "leaf"):
    runs = {}
    for name, binary in (("old", OLD), ("new", NEW)):
        d = os.path.join(OUT, f"{space}-{name}")
        if os.path.exists(d):
            shutil.rmtree(d)
        os.makedirs(d)
        db = os.path.join(d, "thinktank.db")
        src, dst = sqlite3.connect(f"file:{BASE}?mode=ro", uri=True), sqlite3.connect(db)
        src.backup(dst)
        dst.close(), src.close()
        s = Serve(binary, db, space)
        s.search({"q": "warm up"})
        if name == "new":
            # Wait for the index, so every compared search goes through it.
            for _ in range(200):
                ix = (s.status().get("index") or {}).get(space)
                if ix:
                    break
                time.sleep(0.1)
            runs["index"] = (s.status().get("index") or {}).get(space)
        t0 = time.perf_counter()
        runs[name] = [s.search(q) for q in QUERIES]
        runs[name + "_s"] = round(time.perf_counter() - t0, 2)
        s.close()
    same = 0
    first_diff = None
    for i, (a, b) in enumerate(zip(runs["old"], runs["new"])):
        # Scores carry a recency boost from the clock, so runs seconds apart
        # differ in the tenth decimal place; ids, order and cosines must match.
        ka = [(x["id"], x["cosine"]) for x in a["results"]] + [("rel", x["id"]) for x in a["related"]]
        kb = [(x["id"], x["cosine"]) for x in b["results"]] + [("rel", x["id"]) for x in b["related"]]
        if ka == kb:
            same += 1
        elif first_diff is None:
            first_diff = {"query": i, "old": ka[:5], "new": kb[:5]}
    out[space] = {
        "queries": len(QUERIES), "identical": same, "first_diff": first_diff, "index": runs["index"],
        "quality_old": quality(runs["old"]), "quality_new": quality(runs["new"]),
        "seconds_old": runs["old_s"], "seconds_new": runs["new_s"],
    }
    print(json.dumps({space: out[space]}))
json.dump(out, open(os.path.join(OUT, "index_ab.json"), "w"), indent=1)
