# Bench: Rust v2 against Node v1

Measured on 27 Dec 2026 on a developer Mac (Apple M1 Pro, 10 cores, 32 GB) with plenty of other work running: the 1-minute load average sat between 17 and 23 for the whole run. The store was a copy of a real 18,284-memory database, and each edition got its own identical copy. The script is [`parity/sidebyside.py`](parity/sidebyside.py) and the chart is [`bench/side-by-side.html`](bench/side-by-side.html), drawn from [`bench/sidebyside.json`](bench/sidebyside.json) by [`parity/sidebyside_chart.py`](parity/sidebyside_chart.py).

Three editions ran on the same data: v1 (Node), v2 with all-MiniLM-L6-v2 (the default) and v2 with the leaf model (mdbr-leaf-ir, opt in). Latency is measured from the MCP client, from request to reply, so it includes JSON-RPC over stdio. Every latency measure is 100 calls, run in 10 interleaved rounds with the order rotated, so the machine's load fell on all three alike.

## Speed

| | v1 (Node) | v2, MiniLM | v2, leaf | v2 MiniLM against v1 |
|---|---|---|---|---|
| Session startup (spawn to `initialize` reply), p50 / p95 | 260 / 297 ms | **8.9 / 10.5 ms** | 8.7 / 10.3 ms | 29x faster |
| First search with nothing running, p50 (v2 includes starting the daemon and loading the model) | 394 ms | **62 ms** | 101 ms | 6.3x faster |
| `memory_resume`, p50 / p95 | 8.3 / 10.5 ms | 8.4 / 10.1 ms | 8.3 / 10.3 ms | the same |
| `memory_search`, p50 / p95 | 21.2 / 26.9 ms | **20.2 / 23.6 ms** | 37.1 / 58.9 ms | 1.05x p50, 1.14x p95 |
| `memory_save`, p50 / p95 | 13.8 / 18.3 ms | 14.9 / 17.2 ms | 26.9 / 34.5 ms | 8% slower p50, 6% faster p95 |
| 10 sessions searching at once, p50 / p95 | 96 / 247 ms | 103 / 199 ms | 264 / 451 ms | 7% slower p50, 1.24x p95 |
| 10 sessions, throughput | 83 searches/s | 85 searches/s | 35 searches/s | the same |

Warm calls cost about the same in both editions, because both spend that time in SQLite and the same model. The win is everywhere else: a new session is ready in 9 ms instead of 260, and the first search after a restart takes 62 ms instead of 394. Save is about a millisecond slower at p50, from the extra event-log row and the daemon hop.

## Resources

| | v1 (Node) | v2, MiniLM | v2, leaf | v2 MiniLM against v1 |
|---|---|---|---|---|
| RAM, one session idle after the calls above | 443 MB | **129 MB** | 221 MB | 71% less |
| RAM, 10 sessions searching (peak) | 4,334 MB | **235 MB** | 334 MB | 95% less (18x) |
| CPU per search, 10 sessions busy | 83.6 ms | **55.5 ms** | 162 ms | 1.5x less |
| CPU with sessions open and no calls, over 30 s | 0.00% | 0.17% | 0.23% | under 1% of a core for both |
| Program size | 499 MB (Node 54 MB plus 445 MB of `node_modules`) | **4.5 MB**, one binary | 4.5 MB | 111x smaller |
| Program plus the model it needs | 586 MB | **91 MB** | 179 MB (both models) | 6.4x smaller |
| Store on disk | 45.7 MB | 46.6 MB | 101 MB | 0.9 MB more |

v1 runs one Node process per session, each holding its own copy of the model, so its memory grows by about 400 MB a session. v2 runs one daemon for every session, and each extra session costs only its 6 MB relay.

The RAM figures for v2 count the relay and the shared daemon together. Disk for v2 includes the tables v1 already has, plus 0.9 MB for the event log, tasks and board. The leaf model adds 54.7 MB of 768-dimension vectors.

## Search quality

The same store, 50 hand-labeled queries and 50 auto-generated ones. Each query has one memory it was written for. The table counts how often that memory came first, and how often it came in the top 5. MRR is the mean reciprocal rank.

| | v1 (Node) | v2, MiniLM | v2, leaf |
|---|---|---|---|
| Hand-labeled: first / top 5 / MRR | 19 / 36 / 0.553 | 19 / 36 / 0.553 | 24 / 41 / 0.611 |
| Auto-generated: first / top 5 / MRR | 26 / 50 / 0.708 | 26 / 50 / 0.708 | 30 / 48 / 0.734 |

v2 with MiniLM returns the same results as v1, because it reads the same vectors and runs the same queries ([PARITY.md](PARITY.md)).

## Why MiniLM is the default

The rule was the least RAM at a search quality no worse than today's. MiniLM gives today's quality exactly. The leaf model ranks better on hand-labeled queries, but it drops 2 of the 50 auto-generated queries out of the top 5. It also needs 42% more RAM idle and 30% more with 10 sessions busy, takes 1.8x as long per search and uses 2.9x the CPU per search. Its vectors are twice as wide, and sqlite-vec scans them by brute force.

With the in-memory index (next section) speed is no longer the difference: leaf searches take 13.6 ms at p50 against MiniLM's 12.1, with about the same CPU per search. What is left is memory. The leaf index is 11 MB larger, and the daemon keeps both models loaded (MiniLM vectors are still written for v1), which measured about 95 MB more RAM idle. MiniLM stays the default until that trade is decided; `thinktank model leaf` turns leaf on.

## Search speed-ups (28 Dec 2026)

Five changes to the daemon's search path, measured with both builds in the same run (`BENCH_OLD_BIN`), so the machine's load fell on each alike. It was heavy: the 1-minute load average ran from 19 to 80, so the concurrent rows compare best through CPU per search.

1. **An in-memory vector index** of the active memories for the search model: 10.9 MB for MiniLM and 21.9 MB for leaf at 7,118 active rows. It sums each distance in exactly the order and rounding sqlite-vec's build uses (its NEON loop: 16 partial sums with fused multiply-add, then a fixed tree of adds), 4 rows at a time with SIMD, and breaks ties as sqlite-vec does (earlier chunk, then later offset). A self-check against `vec_distance_l2` keeps it off if the arithmetic ever differs. It loads from sqlite-vec's chunk tables in about 100 ms (MiniLM) or 230 ms (leaf), and stays in step with every writer, the Node edition included.
2. **Project-first scan:** blocks with no row in the project are skipped before any distance is computed.
3. **A hot-row cache** (512 rows) and cached prepared statements. Both caches are cleared only when the memories change, which a small fingerprint (count, max id, max `updated_at`) tells cheaply with the new `idx_memories_updated`. Before that, every presence write on a tool call re-synced the index, about 4 ms a search.
4. **An LRU of query embeddings** keyed by the model and the query as the tokenizer sees it (both models lowercase, and runs of whitespace make the same tokens).
5. **Parallel searches:** the vector scan no longer needs a SQLite connection, so the 8 read connections only serve FTS and row reads.

| | MiniLM before | MiniLM after | leaf before | leaf after |
|---|---|---|---|---|
| `memory_search`, 1 session, p50 / p95 | 21.4 / 31.3 ms | **12.1 / 17.3 ms** | 36.1 / 60.0 ms | **13.6 / 19.6 ms** |
| 10 sessions at once: searches/s, p50 | 56/s, 158 ms | **357/s, 27 ms** | 38/s, 252 ms | **368/s, 25 ms** |
| 50 sessions at once: searches/s, p50 | 79/s, 579 ms | **323/s, 136 ms** | 37/s, 1,323 ms | **289/s, 144 ms** |
| 100 sessions at once: searches/s, p50 / p95 | 83/s, 1,168 / 1,687 ms | **377/s, 253 / 369 ms** | 34/s, 2,862 / 4,200 ms | **270/s, 316 / 717 ms** |
| CPU per search, 10 / 50 / 100 sessions | 39 / 56 / 67 ms | **10 / 17 / 12 ms** | 144 / 153 / 165 ms | **9 / 11 / 11 ms** |
| `memory_resume`, `memory_save` p50 | 9.0, 15.7 ms | 8.4, 15.1 ms | 8.4, 26.9 ms | 8.6, 27.2 ms |
| First search after a start, p50 (MiniLM, 15 interleaved starts) | 74 ms | **67 ms** | | |

Where one warm MiniLM search now goes (`THINKTANK_PROFILE=1`, one session): query embedding 3.4 ms (0 on a cache hit), vector scan 0.5 ms, FTS 3.0 ms, rows and scoring 0.5 ms.

Memory: the index is 10.9 MB (MiniLM) or 21.9 MB (leaf); the row cache, the query cache and one more connection add a few MB. Under 100 concurrent sessions the daemon's resident size was 33 MB higher with MiniLM and 23 MB higher with leaf, and 48 MB higher at worst (MiniLM, 50 sessions). The idle readings from this run are not usable: the Mac was under memory pressure, so resident sizes were compressed.

Results don't change. `thinktank debug-index` compares the index with sqlite-vec for 100 real queries, globally and in up to 25 project scopes, at k = 1, 20 and 80: 7,800 of 7,800 identical (ids, order and distances) for each model. `parity/index_ab.py` runs the same 100 queries through `memory_search` on both builds: 100 of 100 identical for each model, and search quality is unchanged (MiniLM MRR 0.645, leaf 0.684 on that set). Parity with v1 stays identical.

## 500 agents on one daemon (parity/load_test.py)

500 simulated agents, each holding a daemon link and posting status with progress and an ETA every 10 s (about 50 writes a second), with a UI subscribed to the push stream:

| | Result |
|---|---|
| Daemon resident memory, idle, then under load | 34 MB, then 226 MB |
| Daemon CPU | 37% of one core |
| Agent post latency, p50 / p95 | 0.7 / 3.6 ms |
| Post to UI push, p50 / p95 | 137 / 259 ms (250 ms coalescing tick) |
| Cold board queries with 500 agents live | `ui.summary` 15 ms, `ui.projects` 16 ms, `ui.room` 12 ms, `ui.tasks` 8 ms, `ui.approvals` 5 ms |

## Notes

- Where the time goes in one warm v2 search (from `THINKTANK_PROFILE=1`): query embedding 3 ms, vector scan 8 to 12 ms (sqlite-vec brute force, with NEON on), FTS 1 to 5 ms, and rows plus scoring 6 to 9 ms.
- Re-embedding a stored row takes 46 ms on average with Accelerate (long notes, up to 512 tokens), and 262 ms on the portable path. That path is what Windows runs. Short queries take about 3 ms on Accelerate.
- To run it yourself: `python3 parity/sidebyside.py <repo> <copy-of-your-db> <queries.json> --out <dir>`, then `python3 parity/sidebyside_chart.py <dir>/sidebyside.json <quality.json> <out.html>`. `BENCH_N`, `BENCH_SESSIONS` and `BENCH_IDLE_S` change the run counts.
