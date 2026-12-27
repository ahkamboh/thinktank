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

Run again on 27 Dec 2026 against the switch-over backup (18,437 memories) with the release build: `memory_stats` identical, 50 of 50 search, 11 of 11 resume and 5 of 5 recent replies identical, recall@5 1.0 for both, and 200 of 200 replayed saves gave identical replies and actions, with identical final stats.

Recall@5 on the auto-generated queries was 1.0 for both editions. Those queries reuse words from the memory they label, so they only check that search finds a memory by its own words. The harder labeled set below is the one that compares models.

## New tools (end to end on a scratch database)

`parity/e2e_tracker.py` passes 44 of 44 checks with two sessions on one daemon. It covers asks and tasks (`item_*`: progress, ETA, late-task flags, wrong status refused), the tracker importer (re-import is a no-op, changed rows update in place), the decision lifecycle, the warning when a declined idea is proposed again, the live board (status, ask, answer), idempotent writes, the resume block (tracker first, then v1's memory text), merges across tools, "D3 is live" in a save moving D3 to live, a secret in a save being redacted, the JSON mode, zod-style validation errors, events carrying lineage, the log being append-only (an UPDATE is refused), and no secret anywhere in the file.

## Transcript ingest (one real transcript, on a database copy)

The transcript was 15 MB, 3,573 lines and 435 turns. Ingest kept 4 durable user statements and recorded 2 approvals: an assistant proposal answered "yes". A second run read nothing new, because it resumes from the stored offset. Tool output, sub-agent prompts, system text and messages relayed from other sessions are skipped. The redactor runs before anything is stored, which the unit tests and the end-to-end check confirm.

## New embedding model: MongoDB/mdbr-leaf-ir

Downloaded from Hugging Face at the pinned revision 4262131b, and every file checked against the repo's SHA-256 or git ids (see SCHEMA.md). All 18,284 memories were re-embedded into `memories_vec2` on a database copy in 640 s (35 ms per row), with the MiniLM vectors kept.

| Check | Result |
|---|---|
| Rust encoder against the official ONNX graph (`sentence_embedding`, run in onnxruntime-node), 304 real texts and 4 edge cases (empty, literal [CLS]/[SEP], accents/CJK/emoji, a 1,800-token text) | min cosine **0.9999999999986** |
| The same for 50 queries with the query prompt | min cosine **0.9999999999985** |
| 50 hand-labeled paraphrase queries, recall@1 / @5 / @10 | MiniLM 19 / 36 / 44, **new model 24 / 41 / 47** |
| The same, MRR@10 | MiniLM 0.548, **new model 0.609** |
| 50 auto-generated queries (the memory's own words), recall@1 / @5 | MiniLM 26 / 50, new model 30 / 48 |
| Replay of the newest 200 saves, Rust on the new model against Node on MiniLM | **200 / 200 same action** |
| Merge and supersede replay (210 saves) | **210 / 210 same reply** (100 merged, 50 superseded) |

The new model scores every pair higher than MiniLM does, so its thresholds were re-tuned with `thinktank tune`, which matches MiniLM's cut-offs by quantile on 1,500 real memories:

| | MiniLM | New model |
|---|---|---|
| dedupe | 0.92 | 0.96 |
| conflict floor | 0.40 | 0.53 |
| search floor | 0.25 | 0.33 |
| related floor | 0.30 | 0.36 |

Nearest-neighbour cosine p50 is 0.72 for MiniLM and 0.78 for the new model. Unrelated query-to-memory p90 is 0.25 and 0.33. Searches use the new model once `thinktank model leaf` is set. MiniLM stays the default: it matches v1's results exactly and uses less RAM and CPU. [BENCH.md](BENCH.md#why-minilm-is-the-default) has the measurements.

## Items, importer and UI API

- `parity/e2e_tracker.py` passes **44 / 44**. On top of the checks above it covers:
  - asks and tasks: ids, owners, the user's own list;
  - `brain_post` with progress and ETA tracking the session's task;
  - ETA moves as events, and the late flag in the resume;
  - per-kind status checks;
  - progress 100 finishing a task;
  - the tracker importer: created, then a no-op on re-run, then an in-place update when a row changes;
  - status mapping and superseded-by links.
- A real approval tracker (895 rows: 705 decisions, 190 asks) imports in 0.19 s into a database copy. A second run changes nothing, and the 52 superseded-by links are kept. The importer's test uses only the made-up `parity/sample-tracker.jsonl`.
- `parity/ui_test.py` passes **22 / 22**: every `ui.*` op answers, and a `ui` connection refuses `call` (memory_save, item_update), `ident`, `warm`, `shutdown` and unknown ops. The database is unchanged afterwards, and a push reaches the UI about 100 ms after an agent's change.
- Hooks: `session-start` stays within its budget (462 / 500 and 197 / 200 tokens) on the store with the tracker imported. `setup --hooks` and `--remove-hooks` on a copy of a real settings.json kept all 11 existing hook events.
