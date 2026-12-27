# thinktank shared schema (v2)

Both editions use this one SQLite file: v1 (Node/TypeScript, with the browser extension) and v2 (Rust, `rust/`). The default location is `~/.thinktank/thinktank.db`, or `%LOCALAPPDATA%\thinktank\thinktank.db` on Windows. `THINKTANK_DB` overrides it. Any edition can open a file another edition wrote, and you can switch editions without losing anything.

**Status: frozen for v2.0.0 and v1.1.0.** Changes after this need a new `schema_version` and a migration that runs in both editions.

## Rules

1. **Additive only.** v2 never renames, drops or retypes anything v1.0.0 uses. v1.0.0 ignores the new tables, so the way back is to point a client at the Node command again.
2. **WAL and a 5 s busy timeout** on every connection. Writes take the lock up front (`BEGIN IMMEDIATE`). Many processes can share the file safely, but in v2 one daemon holds the only connection.
3. **Secrets never reach the file.** Every write path runs the redactor before anything is embedded, indexed, stored or logged, and that includes the event log and transcript ingest.
4. **Times** are epoch milliseconds (`INTEGER`). **Global ids** are ULIDs: 26 characters of Crockford base32, sortable by time.
5. **Lineage.** Everything an agent writes records `agent` (the client: claude-code, cursor, codex, claude-desktop and so on), `app` (the client name and version, plus the account), `session` (the session id) and `parent` (the session that launched it).

## Tables from v1.0.0 (unchanged)

| Table | Purpose |
|---|---|
| `memories` | One row per memory: `id, source, tool, model, ts, project, role, text, kind, status (active/superseded), seen_count, importance, last_seen, sources (JSON provenance), superseded_by, created_at, updated_at` |
| `memories_vec` | sqlite-vec `vec0(embedding float[384])`, rowid = `memories.id`. all-MiniLM-L6-v2, mean pooled and normalized. |
| `memories_fts` | FTS5 `fts5(text)`, rowid = `memories.id` (unicode61 tokenizer). |
| `contradictions` | Superseded pairs: `active_id, superseded_id, texts, sources, ts, topic, project`. |

v2 adds one index, `CREATE INDEX IF NOT EXISTS idx_memories_updated ON memories(updated_at)`, so the daemon can tell cheaply whether the memories changed. SQLite keeps it up to date for every writer, and v1.0.0 doesn't need to know about it.

v2 writes these exactly as v1.0.0 does: the same columns, the same provenance JSON (`{"source","tool","model","ts"}` in that order) and the same importance and recency scores. While `compat_v1` is on (the default), v2 also keeps filling `memories_vec` with MiniLM vectors, so v1.0.0 search and dedupe still work on rows v2 wrote.

## New in v2 (ignored by v1.0.0)

### `tt_meta`: settings and the schema version
```sql
CREATE TABLE IF NOT EXISTS tt_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
```
Keys: `schema_version` (`2`), `embed_primary` (the model used for search: `minilm` or `leaf`), `vec2_model` (`MongoDB/mdbr-leaf-ir@4262131b`), `vec2_dim` (`768`), `compat_v1` (`1` or `0`), and the self-audit thresholds `audit_approved_hours` (48), `audit_building_hours` (24), `audit_owner_hours` (2), `audit_waiting_hours` (24) and `now_ttl_minutes` (15). Auto-capture reads `capture` (`off` turns it off).

### `memories_vec2`: vectors from the new model
```sql
CREATE VIRTUAL TABLE IF NOT EXISTS memories_vec2 USING vec0(embedding float[768]);
```
rowid = `memories.id`. Filled on every save while the model is installed. Rows that lack a vector (for example rows v1.0.0 wrote) are backfilled in the background, but only when the new model is the search model (`embed_primary = leaf`) or `tt_meta.vec2_backfill = 1`, because a full backfill is about 10 minutes of one core. `thinktank backfill --space leaf` does it in the foreground. The model in it is named in `tt_meta.vec2_model`. `memories_vec` stays as it is until v1.1 also reads `memories_vec2`, so going back costs nothing.

**The model, exactly** (v1.1 must reproduce these vectors):
- `MongoDB/mdbr-leaf-ir` at revision `4262131b32c3182bd06e67e92ae69d7bd66e0c5c`, Apache-2.0, from Hugging Face, stored in `~/.thinktank/models/MongoDB/mdbr-leaf-ir/`. SHA-256 of the files: `model.safetensors` 82691b5531ec8323546aa2246f8a5de073aff3bd0d7d98bec0619d2e51ee1297, `onnx/model.onnx` 9546f40fdbf194103951b7dd3bbf82a14489cab8cc55e9540c13f1dce957573f, `onnx/model.onnx_data` c509bc3c7759c3d851cf610b02b47908e5456f334c19743fa74b1a4cee8fdc27, `2_Dense/model.safetensors` b3e7c0e1ef65e39a5ef1ca3bc5e4aef5feafb6e204bd161503145ed062f12c69.
- The tokenizer is identical to all-MiniLM-L6-v2's (BERT uncased WordPiece, truncated at 512 tokens).
- The encoder is 6-layer BERT, 384 wide. Mean pooling over all tokens, then the Dense layer `2_Dense` (384 to 768, with bias, identity activation), then L2 normalization. This equals the ONNX graph's `sentence_embedding` output.
- **Queries** get the prompt `Represent this sentence for searching relevant passages: ` (with the trailing space) prepended. **Stored texts get no prompt.**
- The v2 encoder matches the official ONNX graph to cosine 0.9999999999986 or better on 354 real texts and queries.
- Thresholds (cosine, tuned on the real store): dedupe 0.96, conflict floor 0.53, search floor 0.33, related floor 0.36. MiniLM's are 0.92, 0.40, 0.25 and 0.30.

### `events`: the append-only log
```sql
CREATE TABLE IF NOT EXISTS events (
  seq      INTEGER PRIMARY KEY AUTOINCREMENT,   -- local order
  id       TEXT NOT NULL UNIQUE,                -- ULID
  ts       INTEGER NOT NULL,
  type     TEXT NOT NULL,
  project  TEXT,
  subject  TEXT,             -- 'm:<memory id>', 'd:<decision id>', 'n:<note id>', 'f:<path>'
  agent    TEXT, app TEXT, session TEXT, parent TEXT,
  idem_key TEXT,             -- client-supplied idempotency key
  payload  TEXT NOT NULL     -- JSON, already redacted
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_events_idem ON events(idem_key) WHERE idem_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_events_subject ON events(subject);
CREATE INDEX IF NOT EXISTS idx_events_project_ts ON events(project, ts);
CREATE TRIGGER IF NOT EXISTS events_append_only_u BEFORE UPDATE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_append_only_d BEFORE DELETE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
```
Every save and every status change is one event, written in the same transaction as the table rows it affects. The other tables are projections of the log. Rows written before the log existed, or by v1.0.0, have no events, and `memories` stays the record for those. A write that carries an `idempotency_key` that's already in the log is not applied again. The caller gets the first result back.

Event types: `memory.insert` (memory id, kind, text, source, tool), `memory.observe`, `memory.supersede` (active, old, topic), `memory.save` (the reply, for idempotency), `item.create`, `item.status`, `item.eta`, `item.progress`, `item.update`, `item.reply`, `now.task`, `now.ask`, `now.handoff`, `now.note`, `now.answer`, `now.done`, `ingest.file` (path, byte range, counts), `audit.flag` (item, flag), `report.daily` (day and counts). Auto-capture keeps its byte offset per transcript in `ingest_files`, under the path `capture:<transcript path>`.

### `items`: decisions, asks and tasks
```sql
CREATE TABLE IF NOT EXISTS items (
  id TEXT PRIMARY KEY,                -- ULID
  num INTEGER NOT NULL UNIQUE,        -- one sequence; shown as D12 (decision), A3 (ask), T7 (task), C4 (capture)
  kind TEXT NOT NULL,                 -- decision | ask | task | capture
  project TEXT, area TEXT,
  title TEXT NOT NULL, detail TEXT,
  status TEXT NOT NULL,
  reason TEXT,                        -- why declined, parked, superseded or dropped
  source TEXT, link TEXT,             -- ledger row, mockup path, slack/discord/mail/ticket and its link
  from_who TEXT,                      -- asks: who asked
  suggested_by TEXT, decided_by TEXT,
  owner TEXT,                         -- a session id, an agent, or a person's name
  release TEXT, evidence TEXT,
  superseded_by TEXT,                 -- items.id
  progress INTEGER,                   -- 0-100
  now_doing TEXT,
  started_at INTEGER, eta INTEGER, done_at INTEGER, last_progress_at INTEGER,
  ext_id TEXT,                        -- importer row id ("tracker:L12", "v1-ask:<memory id>"); unique
  agent TEXT, app TEXT, session TEXT, parent TEXT,   -- lineage of whoever created it
  embedding BLOB,                     -- decisions: title vector, for the "already declined?" check
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  status_at INTEGER NOT NULL,         -- when the status last changed
  decided_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_items_project ON items(project, kind, status);
CREATE INDEX IF NOT EXISTS idx_items_owner ON items(owner);
CREATE UNIQUE INDEX IF NOT EXISTS idx_items_ext ON items(ext_id) WHERE ext_id IS NOT NULL;
```
Statuses by kind:
- **decision:** `suggested`, then `approved` / `declined` (with a reason) / `superseded`. An approved decision moves on through `building`, `in_release`, `live` and `verified`; `live` needs the release commit sha in `release`. It can be `waiting` (with a reason) when something holds it up, and any open item can be `parked` with a reason. Open means approved, waiting, building, in_release or live, so not yet verified. Declined items appear in every resume so no agent proposes them again. `area` is the owning team, and `link` holds one link per line (mockups, files). A decision that replaces another sets the old one `superseded` with `superseded_by` pointing at it, and lists and search then show only the current one.
- **capture:** a decision picked up from a conversation by auto-capture: `to_confirm`, then `confirmed` (with `superseded_by` pointing at the decision it became) or `dismissed`. `title` is the statement, `evidence` the redacted quote, `detail` the kind of find (approval, decline, rule, decision, peer or voice-record), `from_who` who said it, `link` a decision it may replace, `created_at` when it was said.
- **ask:** `open`, `answered`, `done`, `stale`.
- **task:** `open`, `working`, `needs` (needs the user), `blocked`, `done`, `dropped`. Progress 100 marks a task done.

Every change is an event. `item.create` holds the first values, including the first ETA. `item.status` holds from and to. `item.eta` holds from, to, `moved` (earlier, later or set) and the reason. `item.progress` holds from and to. `item.update` covers the other fields. So an item's history and the timeline come from the log. The self-audit flags:
- approved but not live past `audit_approved_hours` (48);
- stuck in building past `audit_building_hours` (24);
- no owner past `audit_owner_hours` (2);
- a suggestion waiting past `audit_waiting_hours` (24);
- an ask open past `audit_ask_hours` (24);
- anything past its ETA and not done;
- working with no progress for `audit_progress_hours` (4).

### `now_sessions` and `now_notes`: the live board
```sql
CREATE TABLE IF NOT EXISTS now_sessions (
  session TEXT PRIMARY KEY, parent TEXT, agent TEXT, app TEXT,
  project TEXT, task TEXT, cwd TEXT, pid INTEGER,
  started_at INTEGER NOT NULL, last_seen INTEGER NOT NULL, expires_at INTEGER NOT NULL,
  state TEXT                            -- working | needs | blocked | idle | done (set by brain_post)
);
CREATE TABLE IF NOT EXISTS now_notes (
  id TEXT PRIMARY KEY,                 -- ULID
  kind TEXT NOT NULL,                  -- ask | handoff | note
  project TEXT, from_session TEXT, from_agent TEXT, to_session TEXT,
  text TEXT NOT NULL, status TEXT NOT NULL,   -- open | answered | done
  answer TEXT, ref TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
```
A session counts as live while `expires_at > now`. v2 keeps it fresh from the daemon connection. Other clients heartbeat on each tool call. After `now_ttl_minutes` with no activity, a session drops off the board.

### `ingest_files`: transcript ingest state
```sql
CREATE TABLE IF NOT EXISTS ingest_files (
  path TEXT PRIMARY KEY, source TEXT NOT NULL,
  size INTEGER NOT NULL, mtime INTEGER NOT NULL, offset INTEGER NOT NULL,
  lines INTEGER NOT NULL DEFAULT 0, saved INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
```
`thinktank ingest` reads each transcript from `offset` onward, so a rerun only touches new lines.

## Migration

Both editions run the same idempotent `CREATE ... IF NOT EXISTS` statements above at startup, then set `tt_meta.schema_version = 2` if it is missing. Nothing is rewritten, so the migration is safe on a live file with other processes attached. Backfilling `memories_vec2` happens in the background, in small batches.
