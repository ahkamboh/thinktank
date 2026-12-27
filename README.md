# thinktank

thinktank is one shared memory for all your AI tools. Claude Code, Cursor, Codex and Claude Desktop read and write the same SQLite file on your machine, so a decision you make in one tool is there when you open the next. Nothing leaves the machine. There is no cloud service, no account and no API key.

There are two editions. They use the same database file and schema ([SCHEMA.md](SCHEMA.md)), so you can move from one to the other and back without losing anything.

- **v2, in Rust** ([`rust/`](rust/)). One 5 MB binary, and one background process shared by every session on the machine. Use this one for coding agents on macOS and Windows.
- **v1, in Node** ([`packages/`](packages/) and [`apps/`](apps/)). The original edition. It also has the browser extension that imports ChatGPT and Claude.ai chats, the HTTP server, and optional encryption at rest.

## How it works

Every agent session starts `thinktank serve` as its MCP server. In v2 that process is a thin relay. It answers the MCP handshake itself and passes tool calls over a local socket to one daemon, which holds the database connection and the embedding model for the whole machine. On macOS the socket is a unix socket in `~/.thinktank`. On Windows it is a port on 127.0.0.1 with a token file in `%LOCALAPPDATA%\thinktank`. The daemon starts the first time a session needs it, and exits after 30 minutes with no sessions.

What happens to a memory:

1. Secrets are redacted before anything is embedded or stored: API keys, AWS keys, tokens, private keys, credentialed URLs and `KEY=secret` pairs.
2. A note saved with `memory_save` is kept as written. A repeat merges into the memory it repeats. A short statement that flips an older one (same subject, new value) supersedes it, and the change is logged.
3. Search combines vector search over local sentence embeddings with FTS5 keyword search, scoped to the project, and packs the result into a token budget so an agent gets a short answer.
4. `memory_resume` leads with recent work, then standing constraints and preferences.

Project names match regardless of case and of `-` or `_`. To map another folder name to a project (a git worktree, say), add it to `~/.thinktank/aliases.json`, for example `{ "my-app-worktree": "my-app" }`.

## Install v2

Build it with a current stable Rust toolchain:

```bash
git clone https://github.com/ahkamboh/thinktank
cd thinktank/rust
cargo build --release
mkdir -p ~/.thinktank/bin
cp target/release/thinktank ~/.thinktank/bin/thinktank
```

On Windows, copy `target\release\thinktank.exe` to `%LOCALAPPDATA%\thinktank\bin\`.

Then get the embedding model. If you used v1, you already have it in `~/.thinktank/models` and can skip this step. The script downloads from Hugging Face at a pinned revision and checks every file's hash before keeping it:

```bash
scripts/fetch-models.sh          # all-MiniLM-L6-v2, about 90 MB
scripts/fetch-models.sh --leaf   # optional: MongoDB/mdbr-leaf-ir, about 92 MB
```

Then point your tools at the binary. Each command backs up the config file first and changes only the `thinktank` entry. Add `--dry-run` to see the change without writing it.

```bash
~/.thinktank/bin/thinktank setup --claude          # Claude Code, ~/.claude.json
~/.thinktank/bin/thinktank setup --cursor          # ~/.cursor/mcp.json
~/.thinktank/bin/thinktank setup --codex           # ~/.codex/config.toml
~/.thinktank/bin/thinktank setup --claude-desktop  # quit Claude Desktop first, it rewrites its config on exit
```

Sessions that are already open keep their old server until you restart them.

## Moving from v1 to v2

The memories don't move: both editions use `~/.thinktank/thinktank.db`. What I did on my own machine:

1. Back up the database. SQLite's online backup is safe while sessions are using it:
   `sqlite3 ~/.thinktank/thinktank.db ".backup $HOME/thinktank-backup.db"`
2. Run the `setup` commands above. They replace the Node command in each config with the v2 binary.
3. Check that v2 sees the same store: `~/.thinktank/bin/thinktank call memory_stats '{}'` prints the same totals as v1's `memory_stats`.

v1 and v2 can write the same file at the same time, so sessions still running v1 are fine while you switch. v2 adds tables for its own features (`events`, `items`, `now_sessions` and a few more). v1 ignores them, which is why the way back is a config change and nothing else.

## Switching back to v1

From the repo root, let v1's own setup rewrite the configs to the Node command:

```bash
node packages/cli/dist/cli.js setup --claude --cursor --codex --claude-desktop
```

Or edit `mcpServers.thinktank` in each config back to:

```json
{ "command": "/opt/homebrew/bin/node", "args": ["--no-warnings=ExperimentalWarning", "/path/to/thinktank/packages/cli/dist/cli.js", "serve"] }
```

Then stop the v2 daemon with `~/.thinktank/bin/thinktank stop`. The database needs no change.

## Tools

The five memory tools have the same names, arguments and reply text in both editions.

| Tool | What it does |
|---|---|
| `memory_resume` | Loads a project's context at the start of a session, within a token budget. |
| `memory_search` | Semantic and keyword search over active memories. |
| `memory_save` | Saves a note. Repeats merge, and a contradicting short statement supersedes the older one. |
| `memory_recent` | The most recently seen memories. |
| `memory_stats` | Counts by kind and status, contradictions, and the database path. |

v2 adds a tracker for work that several agents share:

| Tool | What it does |
|---|---|
| `decision_suggest` | Records something an agent proposed, or something you approved, with where it came from. Warns when a similar idea was declined before. |
| `decision_set_status` | Moves a decision along: approved, building, in_release, live, verified. Declined and parked need a reason. |
| `decision_list` | Lists decisions by status. |
| `item_add` | Tracks a task (work in progress) or an ask (a request from a person, or one assigned to you). |
| `item_update` | Updates progress, ETA, status or owner. Every change, including each ETA move and its reason, is kept in the item's history. |
| `item_list` | Lists tasks, asks and decisions, with filters for kind, project and owner. |
| `brain_now` | The live board: which sessions are working on what, tasks with progress and ETA, open asks and handoffs, and self-audit warnings. |
| `brain_post` | Posts your status, asks another session something, leaves a handoff, or closes one. |

`memory_resume` puts the tracker's warnings and open items above the memories, inside the same token budget. The self-audit flags work that was approved but isn't live after 48 hours, tasks stuck in building, items with no owner and ETAs that have passed.

Every v2 tool also takes `format: "json"`. Every write is kept in an append-only `events` table with the agent, app and session that made it, and a write that carries an `idempotency_key` is applied once.

## Claude Code hooks (optional)

MCP instructions ask agents to use thinktank. Hooks make it automatic in Claude Code:

```bash
~/.thinktank/bin/thinktank setup --hooks --dry-run   # show the change
~/.thinktank/bin/thinktank setup --hooks             # install
~/.thinktank/bin/thinktank setup --remove-hooks      # take them out again
```

`SessionStart` injects the project's resume (500 tokens by default, `THINKTANK_HOOK_BUDGET`), and `PreCompact` reminds the session to save before compaction. A hook that fails prints nothing and exits 0, so it never blocks a session. `setup` backs up `~/.claude/settings.json` first and keeps every hook already there.

`Stop` runs auto-capture. At the end of each turn it hands the transcript to the daemon and returns at once. The daemon reads the new lines in the background and queues any approval, rule or decision nobody saved as a capture to confirm (`C7`), with the words, the session and the time. Anything close to what is already stored is skipped. Agents confirm a capture with `decision_suggest {from_capture: "C7"}` or dismiss it with `item_update`. If a session leaves items with no owner or captures to confirm, the user sees a one-line warning. Nothing leaves the machine. `thinktank capture off` turns it off.

Only the user's own words count as approvals: relayed messages are kept as a teammate's, and voice call records as low confidence. Secrets and personal details are masked before a capture is stored. `thinktank report` shows approved decisions not live past their ETA, the captures to confirm, and what got done per project, whenever you ask for it. See [rust/HOOKS.md](rust/HOOKS.md).

## Configuration

| Variable | Default | What it sets |
|---|---|---|
| `THINKTANK_DB` | `~/.thinktank/thinktank.db` (Windows: `%LOCALAPPDATA%\thinktank\thinktank.db`) | The database file. The daemon's socket, lock and log sit next to it. |
| `THINKTANK_MODELS` | `~/.thinktank/models` | Where the embedding models are. |
| `THINKTANK_ALIASES` | `aliases.json` next to the database | Folder name to project mappings. |
| `THINKTANK_EMBED` | unset | `minilm` or `leaf` pins the search model for a daemon this session starts. |
| `THINKTANK_IDLE_EXIT_SECS` | `1800` | How long the daemon waits with no sessions before it exits. |
| `THINKTANK_HOOK_BUDGET` | `500` | Tokens the SessionStart hook may inject. |
| `THINKTANK_PORTABLE_MATH` | unset | `1` uses the pure-Rust maths path on macOS instead of Accelerate. |
| `THINKTANK_INDEX` | unset | `0` turns off the daemon's in-memory vector index and row cache, so searches go through sqlite-vec as before. |

The search model is stored in the database: `thinktank model` shows it, and `thinktank model leaf` or `thinktank model minilm` changes it for every session. Before switching to `leaf`, run `thinktank backfill --space leaf` once to embed the existing memories with it. Saves keep filling the MiniLM index either way, so v1 keeps working on rows v2 wrote.

Other commands: `thinktank status` (daemon pid, sessions, memory use, vector counts), `thinktank stop`, `thinktank call <tool> '<json>'`, and `thinktank ingest --dry-run`, which shows what it would keep from local Claude Code and Codex transcripts without writing anything.

## Speed and resources

Measured side by side on one Mac (Apple M1 Pro, 32 GB, with other work running), each edition on its own copy of the same 18,284-memory store. Each latency is 100 calls. The full method, the leaf model's numbers and the search quality results are in [rust/BENCH.md](rust/BENCH.md), and the chart is [rust/bench/side-by-side.html](rust/bench/side-by-side.html).

| | v1 (Node) | v2 (Rust) | Difference |
|---|---|---|---|
| Session startup, p50 | 260 ms | 8.9 ms | 29x faster |
| First search after a restart, p50 | 394 ms | 62 ms | 6.3x faster |
| `memory_search`, p50 / p95 | 21.2 / 26.9 ms | 20.2 / 23.6 ms | about the same |
| `memory_resume`, p50 | 8.3 ms | 8.4 ms | the same |
| `memory_save`, p50 | 13.8 ms | 14.9 ms | 1 ms slower |
| RAM, one session | 443 MB | 129 MB | 71% less |
| RAM, 10 sessions searching | 4,334 MB | 235 MB | 95% less |
| CPU per search, 10 sessions busy | 83.6 ms | 55.5 ms | 1.5x less |
| CPU while idle | 0.00% | 0.17% | both under 1% of a core |
| Program size | 499 MB (Node plus `node_modules`) | 4.5 MB | 111x smaller |
| Store on disk | 45.7 MB | 46.6 MB | 0.9 MB more |

Warm calls cost about the same in both, since both spend that time in SQLite and the same model. v2 saves its time at startup, and its memory by loading the model once for every session instead of once per session.

## The Node edition (v1)

v1 is still the edition for importing web chats. To set it up:

```bash
pnpm install
pnpm -r build
node packages/cli/dist/cli.js setup --cursor --claude --claude-desktop --codex
node packages/cli/dist/cli.js setup --daemon   # macOS login item serving localhost:4319 for the extension
node packages/cli/dist/cli.js serve --http     # or run the HTTP server yourself
node packages/cli/dist/cli.js ingest conversations.json --project=my-app   # import a ChatGPT or Claude.ai export
node packages/cli/dist/cli.js demo             # a narrated demo on a throwaway database
```

Load `apps/extension/dist` unpacked in `chrome://extensions` to get the "Import to memory" button on ChatGPT and Claude.ai ([apps/extension/README.md](apps/extension/README.md)). The extension sends only to `127.0.0.1`.

If an app can't start v1 after a Node upgrade or after you move the repo, run `node packages/cli/dist/cli.js setup --repair`. It rewrites only the entries whose Node or CLI path is gone.

v1 can encrypt memory text at rest (AES-256-GCM): set `THINKTANK_ENCRYPT=1` and give a key with `THINKTANK_KEY` or a key file. With encryption on, the plaintext keyword index is skipped, so search is vector-only. v2 doesn't support encryption yet and refuses to open a database while `THINKTANK_ENCRYPT` is set.

| Package | What it is |
|---|---|
| `packages/core` | Storage, embeddings, redaction, encryption, merge engine, retrieval |
| `packages/mcp-server` | MCP server over stdio and Streamable HTTP, plus the localhost `/ingest` endpoint |
| `packages/cli` | `thinktank setup`, `serve`, `ingest` and `demo` |
| `packages/ingest` | ChatGPT and Claude.ai export parsers |
| `apps/extension` | The "Import to memory" browser button (MV3) |

## Privacy

Everything stays on your machine. The v2 daemon listens only on its unix socket, or on 127.0.0.1 with a token on Windows. It starts with an empty environment plus the few variables it needs, so it never holds your apps' tokens. Redaction runs on every way in, so a pasted key is never embedded, indexed or written to disk. There is no telemetry.

## Develop

v2:

```bash
cd rust
cargo test
```

The scripts in [`rust/parity/`](rust/parity/) compare v1 and v2 on a copy of a database: stats, keyword and semantic search results, and a replay of saves. [rust/PARITY.md](rust/PARITY.md) has the latest results. GitHub Actions runs the tests on macOS and Windows for every pull request, and builds release binaries for `v2.*` tags.

v1:

```bash
pnpm install
pnpm -r build
pnpm -r typecheck
pnpm --filter @thinktank/core test
pnpm --filter @thinktank/ingest test
```

## License

[MIT](LICENSE) (c) ahkamboh
