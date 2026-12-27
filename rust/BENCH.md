# Bench: Rust v2 against Node v1

Measured on 27 Dec 2026 on Ali's Mac (Apple Silicon, 10 cores, 32 GB, with many other apps running), using a **copy** of the real 18,284-memory store, all-MiniLM-L6-v2, and `memory_search` with 50 real queries. The script is [`parity/bench.py`](parity/bench.py). Latency is measured from the MCP client, from request to reply, and includes JSON-RPC over stdio.

## Size on disk

| | Node v1 | Rust v2 |
|---|---|---|
| Program | 445 MB `node_modules` (onnxruntime-node 208 MB, onnxruntime-web 90 MB, transformers.js 47 MB) plus Node itself | **4.3 MB**, one binary |
| Model | 87 MB ONNX (shared) | the same 87 MB file, read directly |

## Memory (resident)

| | Node v1 | Rust v2 |
|---|---|---|
| One session, idle | 112 MB | client **6 MB**, plus the daemon at 27 MB before the model loads |
| One session, after the first search | 356 MB | client 6 MB, plus the daemon at 107 MB |
| 10 sessions | **4,328 MB** (10 processes, each loading the model) | **62 MB** of clients plus a 156 MB daemon, about 218 MB in all |
| 100 sessions | about 35 GB (not run) | 606 MB of clients plus a 174 MB daemon |

## Speed

| | Node v1 | Rust v2 |
|---|---|---|
| Client startup (spawn to `initialize` reply) | 250 to 1,036 ms | **10 ms** |
| First search with nothing running (Rust: includes starting the daemon and loading the model) | 197 ms (model load) | **58 ms** |
| Warm search, 1 client, p50 / p95 | 22.9 / 28.9 ms | **18.4 / 21.7 ms** |
| 10 clients at once, p50 / p95 | 125 / 283 ms | **104 / 174 ms** |
| 10 clients, throughput | 66 searches/s | **89 searches/s** |
| 100 clients at once (500 searches together), p50 / p95 | not run (out of memory) | 1,054 / 1,443 ms, at 88 searches/s |

Where the time goes in one warm Rust search (from `THINKTANK_PROFILE=1`): query embedding 3 ms, vector scan 8 to 12 ms (sqlite-vec brute force, with NEON on), FTS 1 to 5 ms, and rows plus scoring 6 to 9 ms. At 100 simultaneous clients the daemon is bound by throughput: 8 read connections, with embedding outside every lock. An in-memory or ANN vector index is the next step if the store grows well past today's 18k rows.

## Notes

- One daemon serves every session, so the model loads once. Clients are thin stdio relays.
- Re-embedding a stored row takes 46 ms on average with Accelerate (long notes, up to 512 tokens), and 262 ms on the portable path. That path is what Windows runs. Short queries take about 3 ms on Accelerate.
