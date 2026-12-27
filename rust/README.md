# thinktank v2 (Rust)

The lightweight edition of thinktank: one small binary, no Node and no browser extension, for macOS and Windows. It reads and writes the same `thinktank.db` as the Node edition (see [SCHEMA.md](../SCHEMA.md)), so you can switch either way without losing anything.

## How it works

```
Claude Code / Cursor / Codex / Desktop ──stdio──▶ thinktank serve  (thin client, ~2 MB resident)
                                                       │ unix socket (macOS) or 127.0.0.1 + token (Windows)
                                                       ▼
                                              thinktank daemon  (one per machine)
                                              holds the DB connection and the models once
```

- `thinktank serve` is what every MCP client config runs. It answers the MCP handshake itself and forwards tool calls to the daemon.
- The daemon starts on demand the first time any client needs it. It runs detached with a minimal environment, so it never holds an app's tokens. It exits on its own after 30 minutes with no clients (`THINKTANK_IDLE_EXIT_SECS`), and restarts itself when the binary is replaced.
- Searches in the daemon use an in-memory vector index of the active memories (about 11 MB for MiniLM at 7k active rows). It sums each distance in exactly the order and rounding sqlite-vec uses, so results are identical to the SQL path, and it stays in step with every writer, the Node edition included, through `PRAGMA data_version`. A hot-row cache and an LRU of query embeddings sit next to it. `THINKTANK_INDEX=0` turns them off.
- Embeddings run in-process with no ML runtime. The ONNX weights are read directly and the BERT encoder is implemented here. Matrix maths uses Apple Accelerate on macOS and a portable pure-Rust path elsewhere (`THINKTANK_PORTABLE_MATH=1` forces it on macOS too).
- The models are all-MiniLM-L6-v2, which v1 uses (`memories_vec`), and optionally MongoDB/mdbr-leaf-ir (`memories_vec2`). Searches use the model named in `tt_meta.embed_primary`. Saves keep filling the MiniLM index while `compat_v1` is on, so the Node edition keeps working on rows v2 wrote.

## Tools

The five v1 tools keep the same names, arguments and reply text: `memory_resume`, `memory_search`, `memory_save`, `memory_recent` and `memory_stats`. Each one also accepts `format: "json"`.

New in v2:

| Tool | What it does |
|---|---|
| `decision_suggest` | Records a suggestion (`suggested`) or an approval (`approved`), with its source. Warns if a similar idea was declined before. |
| `decision_set_status` | Moves an item through `approved`, `building`, `in_release`, `live` and `verified`, or marks it `declined` or `parked` with a reason. |
| `decision_list` | Lists items by status: `open`, `waiting`, `declined`, `all`, or a single status. |
| `brain_now` | Shows the live board: who is working on what, open asks and handoffs, open approvals and self-audit warnings. |
| `brain_post` | Sets your status, asks another session something, leaves a handoff, or answers or closes one. |

`memory_resume` puts tracker and board items above the memories, within its token budget. These are self-audit warnings (approved but not live past 48 h, stuck in building, no owner, suggestions waiting on a decision), open approvals, asks and handoffs, and declined ideas. With nothing to show, the reply is exactly v1's.

Every write is also an event in the append-only `events` table, with the agent, app, session and parent session. Claude Code gives its MCP servers `CLAUDE_CODE_SESSION_ID`, `CLAUDE_CODE_HOST_SESSION_ID` and `CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS`, so lineage is recorded with no effort from the agent. Writes that carry an `idempotency_key` are applied once.

## Commands

```
thinktank serve            # what client configs run
thinktank status           # daemon pid, clients, resident memory, vector counts
thinktank stop             # ask the daemon to exit
thinktank call memory_stats '{}'
thinktank ingest --dry-run # show what transcript ingest would keep (nothing is written)
thinktank ingest           # read new lines of ~/.claude/projects and ~/.codex/sessions logs
thinktank backfill --space leaf
```

## Build and install

```
cd rust
cargo build --release      # target/ stays inside rust/
mkdir -p ~/.thinktank/bin
cp target/release/thinktank ~/.thinktank/bin/thinktank
scripts/fetch-models.sh    # only if ~/.thinktank/models has no all-MiniLM-L6-v2 yet (v1 fills it)
```

Replace the binary with `rm` then `cp`, not `cp` over it: macOS kills a signed binary that was overwritten in place. A running daemon notices the new binary and exits, and the next call starts the new one.

## Switching a client to v2, and back

`thinktank setup --claude` (or `--cursor`, `--codex`, `--claude-desktop`) points the client's `mcpServers.thinktank` at the binary it runs from, after backing up the file:

```json
{ "command": "/Users/me/.thinktank/bin/thinktank", "args": ["serve"] }
```

The way back is the Node command, which keeps working on the same database. v1's own `setup` writes it again:

```json
{ "command": "/opt/homebrew/bin/node", "args": ["--no-warnings=ExperimentalWarning", "/Users/me/thinktank/packages/cli/dist/cli.js", "serve"] }
```

Claude Desktop rewrites its config when it quits, so edit that file only while Desktop is closed. The root [README](../README.md) has the whole switch-over.

## Not yet in v2

- The Node edition's optional at-rest encryption (`THINKTANK_ENCRYPT`). v2 refuses to open a database while it is set.
- The browser extension and `serve --http`, which stay in the Node edition.
- An ANN index. Brute-force sqlite-vec is about 5 ms at today's 18k rows, and HNSW is planned for when a store passes about 200k rows.
- Reading Cursor's history, which is stored in a binary database.
