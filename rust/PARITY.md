# Parity: Rust v2 against Node v1 (6bac070)

Both editions ran side by side on **copies** of a real store, the backup taken on 27 Dec 2026: 18,284 memories, 7,118 active, 232 contradictions. The live database was never opened. Queries and results come from real memories, so they stay outside the repository. This page has aggregate numbers only.

Setup: Node 26.8.1 (SQLite 3.53.4, sqlite-vec 0.1.9, transformers.js 3.8.1, onnxruntime-node 1.21) against Rust v2 (SQLite 3.55.0 bundled, sqlite-vec 0.1.9, its own MiniLM encoder). Both use all-MiniLM-L6-v2 and the same `memories_vec` index. The harness is in [`parity/`](parity/).

## Result: green

| Check | Result |
|---|---|
| `memory_stats` through both MCP servers | **identical** |
| FTS5 rows and bm25 scores, 50 queries (up to 80 rows each) | **50 / 50 identical** |
| Hybrid search top-5 ids, 50 queries (half scoped to a project) | **50 / 50 identical**, no tie-order differences |
| Full `memory_search` reply text, 50 queries | **50 / 50 identical** |
| Full `memory_resume` reply text (8 largest projects, `thinktank`, an unknown project, all projects) | **11 / 11 identical** |
| Full `memory_recent` reply text | **5 / 5 identical** |
| Replay of the newest 200 saves (removed from two copies, saved again in order) | **200 / 200 identical replies**, final stats identical |
| Replay that forces merges and supersedes (100 verbatim re-saves, 50 revised re-saves, 30 contradiction pairs) | **210 / 210 identical replies** (100 merged, 50 superseded, 60 inserted), final stats identical |
| Re-embedding 2,000 stored rows, compared with the vectors Node stored | min cosine **0.9999995**, none below 0.9999. The portable maths path gives min 0.9999997 on 300 rows. |
| Text functions over all 18,284 memory texts: redaction, sentence split, kind, noise and trivial filters, note chunking | **0 mismatches** |
| `contradicts` and `addsInformation` over 14,095 text pairs | **0 mismatches** |
| `projectKey` over all 266 stored project names plus edge cases | **0 mismatches** |

The 18k stored MiniLM vectors stay valid in v2, and switching editions changes no answer.

Recall@5 on the auto-generated queries was 1.0 for both editions. Those queries reuse words from the memory they label, so they only check that search finds a memory by its own words. The harder labeled set below is the one that compares models.

## New tools (end to end on a scratch database)

`parity/e2e_tracker.py` passes 28 of 28 checks with two sessions on one daemon. It covers the decision lifecycle, the warning when a declined idea is proposed again, the live board (status, ask, answer), idempotent writes, the resume block (tracker first, then v1's memory text), merges across tools, "D3 is live" in a save moving D3 to live, a secret in a save being redacted, the JSON mode, zod-style validation errors, events carrying lineage, the log being append-only (an UPDATE is refused), and no secret anywhere in the file.

## Transcript ingest (one real transcript, on a database copy)

The transcript was 15 MB, 3,573 lines and 435 turns. Ingest kept 4 durable user statements and recorded 2 approvals: an assistant proposal answered "yes". A second run read nothing new, because it resumes from the stored offset. Tool output, sub-agent prompts, system text and messages relayed from other sessions are skipped. The redactor runs before anything is stored, which the unit tests and the end-to-end check confirm.

## New embedding model

Pending the download OK for MongoDB/mdbr-leaf-ir. This section will hold recall@5 for MiniLM against the new model on 50 hand-labeled queries, the backfill time, and the re-tuned thresholds from `thinktank tune`.
