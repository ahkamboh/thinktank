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

v2 writes these exactly as v1.0.0 does: the same columns, the same provenance JSON (`{"source","tool","model","ts"}` in that order) and the same importance and recency scores. While `compat_v1` is on (the default), v2 also keeps filling `memories_vec` with MiniLM vectors, so v1.0.0 search and dedupe still work on rows v2 wrote.

## New in v2 (ignored by v1.0.0)

### `tt_meta`: settings and the schema version
```sql
CREATE TABLE IF NOT EXISTS tt_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
```
Keys: `schema_version` (`2`), `embed_primary` (the model used for search: `minilm` or `leaf`), `vec2_model` (`MongoDB/mdbr-leaf-ir@4262131b`), `vec2_dim` (`768`), `compat_v1` (`1` or `0`), and the self-audit thresholds `audit_approved_hours` (48), `audit_building_hours` (24), `audit_owner_hours` (2), `audit_waiting_hours` (24) and `now_ttl_minutes` (15).

### `memories_vec2`: vectors from the new model
```sql
CREATE VIRTUAL TABLE IF NOT EXISTS memories_vec2 USING vec0(embedding float[768]);
```
rowid = `memories.id`. Filled on every save and backfilled in the background for rows that lack a vector (for example rows v1.0.0 wrote). The model in it is named in `tt_meta.vec2_model`. Queries are embedded with the model's query prompt and documents without it. `memories_vec` stays as it is until v1.1 also reads `memories_vec2`, so going back costs nothing.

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

Event types: `memory.insert` (memory id, kind, text, source, tool), `memory.observe`, `memory.supersede` (active, old, topic), `decision.create`, `decision.status` (from, to, reason, release, evidence), `now.task`, `now.ask`, `now.handoff`, `now.answer`, `now.done`, `ingest.file` (path, byte range, counts), `audit.flag` (decision, flag).

### `decisions`: suggestions, approvals and their release state
```sql
CREATE TABLE IF NOT EXISTS decisions (
  id            TEXT PRIMARY KEY,     -- ULID
  num           INTEGER NOT NULL UNIQUE,  -- short number, shown as D<num>
  project       TEXT,
  title         TEXT NOT NULL,        -- one line: what was suggested or approved
  detail        TEXT,
  status        TEXT NOT NULL,
  reason        TEXT,                 -- why declined, parked or superseded
  source        TEXT,                 -- ledger row, mockup path, message
  suggested_by  TEXT,
  decided_by    TEXT,
  owner         TEXT,                 -- session that builds it
  release       TEXT,
  evidence      TEXT,
  superseded_by TEXT,                 -- decisions.id
  agent TEXT, app TEXT, session TEXT, parent TEXT,   -- lineage of whoever created it
  embedding     BLOB,                 -- title vector (primary model), for "already declined?" checks
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  status_at     INTEGER NOT NULL,     -- when the status last changed
  decided_at    INTEGER
);
CREATE INDEX IF NOT EXISTS idx_decisions_project_status ON decisions(project, status);
```
Lifecycle: `suggested`, then `approved` / `declined` (with a reason) / `superseded`. An approved item moves on through `building`, `in_release`, `live` and `verified`. Any open item can be `parked` with a reason. Open means approved, building, in_release or live, so not yet verified. Waiting means suggested. Declined items appear in every resume so no agent proposes them again.

### `now_sessions` and `now_notes`: the live board
```sql
CREATE TABLE IF NOT EXISTS now_sessions (
  session TEXT PRIMARY KEY, parent TEXT, agent TEXT, app TEXT,
  project TEXT, task TEXT, cwd TEXT, pid INTEGER,
  started_at INTEGER NOT NULL, last_seen INTEGER NOT NULL, expires_at INTEGER NOT NULL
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
