#!/usr/bin/env python3
"""Differential test of the text functions: Node vs Rust on every memory text.

  python3 -I text_diff.py <repo-root> <db-copy> <work-dir>

Prints counts only (no memory text), and writes the first mismatches to
<work-dir>/text_diffs.json for local inspection.
"""
import json, os, random, sqlite3, subprocess, sys

REPO, DB, WORK = sys.argv[1:4]
HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.environ.get("THINKTANK_BIN") or os.path.join(HERE, "..", "bin", "thinktank")
con = sqlite3.connect(DB)
rows = con.execute("SELECT id, text, project FROM memories ORDER BY id").fetchall()
con.close()
texts = [t for _, t, _ in rows]
rng = random.Random(7)
pairs = [[texts[i], texts[i + 1]] for i in range(0, len(texts) - 1, 3)]
pairs += [[rng.choice(texts), rng.choice(texts)] for _ in range(3000)]
short = [t for t in texts if len(t) <= 240]
pairs += [[rng.choice(short), rng.choice(short)] for _ in range(5000)]
projects = sorted({p for _, _, p in rows if p}) + ["Think_Tank", " think-tank ", "acme.landingpage", "ＴＨＩＮＫ"]
inp = os.path.join(WORK, "text_in.json")
json.dump({"texts": texts, "pairs": pairs, "projects": projects}, open(inp, "w"))
subprocess.run(["/opt/homebrew/bin/node", "--no-warnings=ExperimentalWarning", os.path.join(HERE, "node_text.mjs"), REPO, inp, os.path.join(WORK, "text_node.json")], check=True)
subprocess.run([RUST, "debug-text", inp, os.path.join(WORK, "text_rust.json")], check=True)
a = json.load(open(os.path.join(WORK, "text_node.json")))
b = json.load(open(os.path.join(WORK, "text_rust.json")))
res = {"texts": len(texts), "pairs": len(pairs), "projects": len(projects)}
diffs = {}
for field in ["redact", "found", "sentences", "classify", "trivial", "noise", "chunks", "note"]:
    bad = [i for i, (x, y) in enumerate(zip(a["texts"], b["texts"])) if x[field] != y[field]]
    res[field + "_mismatch"] = len(bad)
    diffs[field] = [(rows[i][0], a["texts"][i][field], b["texts"][i][field]) for i in bad[:5]]
bad = [i for i, (x, y) in enumerate(zip(a["pairs"], b["pairs"])) if x != y]
res["pair_mismatch"] = len(bad)
res["pairs_contradict_node"] = sum(1 for x in a["pairs"] if x[0])
res["pairs_adds_info_node"] = sum(1 for x in a["pairs"] if x[1])
diffs["pairs"] = [(pairs[i][0][:200], pairs[i][1][:200], a["pairs"][i], b["pairs"][i]) for i in bad[:5]]
res["project_mismatch"] = sum(1 for x, y in zip(a["projects"], b["projects"]) if x != y)
json.dump(diffs, open(os.path.join(WORK, "text_diffs.json"), "w"), indent=1)
json.dump(res, open(os.path.join(WORK, "text_parity.json"), "w"), indent=1)
print(json.dumps(res, indent=1))
