//! The v2 additions on the shared schema (see SCHEMA.md): the append-only
//! event log, the decision tracker (suggestions, approvals, releases), the
//! live board (who is working on what, asks, handoffs) and the self-audit
//! that puts stuck items at the top of every resume.

use crate::format::clip;
use crate::items::{self, age};
use crate::js::{self, now_ms};
use crate::store::{Res, Store};
use crate::tools::Brain;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

// ---------------------------------------------------------------------------
// Identity and lineage
// ---------------------------------------------------------------------------

/// Who is calling: filled by the thin client from the MCP handshake and the
/// environment the client app gives its MCP servers.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Ident {
    pub agent: Option<String>,
    pub app: Option<String>,
    pub session: Option<String>,
    pub parent: Option<String>,
    pub cwd: Option<String>,
    pub pid: Option<i64>,
}

impl Ident {
    pub fn label(&self) -> String {
        match (&self.agent, &self.session) {
            (Some(a), Some(s)) => format!("{a} {}", short_session(s)),
            (Some(a), None) => a.clone(),
            (None, Some(s)) => short_session(s),
            _ => "unknown".into(),
        }
    }
}

pub fn short_session(s: &str) -> String {
    let t: String = s.chars().take(8).collect();
    t
}

// ---------------------------------------------------------------------------
// ULIDs
// ---------------------------------------------------------------------------

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

fn seed() -> u64 {
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut b = [0u8; 8];
            if f.read_exact(&mut b).is_ok() {
                s ^= u64::from_le_bytes(b);
            }
        }
    }
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(now_ms() as u64);
    h.write_u32(std::process::id());
    s ^ h.finish()
}

fn next_rand() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| STATE.store(seed() | 1, Ordering::Relaxed));
    // splitmix64 step: uniqueness, not secrecy, is what ids need.
    let mut z = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A new ULID: 48-bit millisecond time + 80 random bits, Crockford base32.
pub fn ulid() -> String {
    let t = now_ms() as u128 & ((1u128 << 48) - 1);
    let r = ((next_rand() as u128) << 16) | (next_rand() as u128 & 0xFFFF);
    let mut v = (t << 80) | (r & ((1u128 << 80) - 1));
    let mut out = [0u8; 26];
    for i in (0..26).rev() {
        out[i] = CROCKFORD[(v & 31) as usize];
        v >>= 5;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

pub const VEC2_DIM: usize = 768;

pub fn init_schema(conn: &Connection) -> Res<()> {
    conn.execute_batch(&format!(
        "
CREATE TABLE IF NOT EXISTS tt_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS events (
  seq      INTEGER PRIMARY KEY AUTOINCREMENT,
  id       TEXT NOT NULL UNIQUE,
  ts       INTEGER NOT NULL,
  type     TEXT NOT NULL,
  project  TEXT,
  subject  TEXT,
  agent    TEXT, app TEXT, session TEXT, parent TEXT,
  idem_key TEXT,
  payload  TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_events_idem ON events(idem_key) WHERE idem_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_events_subject ON events(subject);
CREATE INDEX IF NOT EXISTS idx_events_project_ts ON events(project, ts);
CREATE TRIGGER IF NOT EXISTS events_append_only_u BEFORE UPDATE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_append_only_d BEFORE DELETE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TABLE IF NOT EXISTS now_sessions (
  session TEXT PRIMARY KEY, parent TEXT, agent TEXT, app TEXT,
  project TEXT, task TEXT, cwd TEXT, pid INTEGER,
  started_at INTEGER NOT NULL, last_seen INTEGER NOT NULL, expires_at INTEGER NOT NULL,
  state TEXT
);
CREATE TABLE IF NOT EXISTS now_notes (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  project TEXT, from_session TEXT, from_agent TEXT, to_session TEXT,
  text TEXT NOT NULL, status TEXT NOT NULL,
  answer TEXT, ref TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS ingest_files (
  path TEXT PRIMARY KEY, source TEXT NOT NULL,
  size INTEGER NOT NULL, mtime INTEGER NOT NULL, offset INTEGER NOT NULL,
  lines INTEGER NOT NULL DEFAULT 0, saved INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS memories_vec2 USING vec0(embedding float[{VEC2_DIM}]);
INSERT OR IGNORE INTO tt_meta(key, value) VALUES ('schema_version', '2');
"
    ))
    .map_err(e)?;
    // Columns added after the first v2 drafts.
    let has_state: bool = conn
        .query_row("SELECT COUNT(*) FROM pragma_table_info('now_sessions') WHERE name = 'state'", [], |r| r.get::<_, i64>(0))
        .map(|n| n > 0)
        .map_err(e)?;
    if !has_state {
        conn.execute_batch("ALTER TABLE now_sessions ADD COLUMN state TEXT").map_err(e)?;
    }
    crate::items::schema(conn)
}

pub fn meta_get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM tt_meta WHERE key = ?", [key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
}

pub fn meta_set(conn: &Connection, key: &str, value: &str) -> Res<()> {
    conn.execute(
        "INSERT INTO tt_meta(key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map(|_| ())
    .map_err(e)
}

pub fn meta_num(conn: &Connection, key: &str, default: i64) -> i64 {
    meta_get(conn, key).and_then(|v| v.parse().ok()).unwrap_or(default)
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Append one event. Call inside the transaction of the change it records.
pub fn append(
    conn: &Connection,
    kind: &str,
    project: Option<&str>,
    subject: Option<&str>,
    who: &Ident,
    idem: Option<&str>,
    payload: &Value,
) -> Res<String> {
    let id = ulid();
    conn.execute(
        "INSERT INTO events (id, ts, type, project, subject, agent, app, session, parent, idem_key, payload)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            id,
            now_ms(),
            kind,
            project,
            subject,
            who.agent,
            who.app,
            who.session,
            who.parent,
            idem,
            payload.to_string()
        ],
    )
    .map_err(e)?;
    Ok(id)
}

/// The reply recorded for an idempotency key, if that write already happened.
pub fn idem_reply(conn: &Connection, key: &str) -> Res<Option<String>> {
    let payload: Option<String> = conn
        .query_row("SELECT payload FROM events WHERE idem_key = ?", [key], |r| r.get(0))
        .optional()
        .map_err(e)?;
    Ok(payload.and_then(|p| {
        serde_json::from_str::<Value>(&p)
            .ok()
            .and_then(|v| v["reply"].as_str().map(str::to_string))
    }))
}

/// Kept for callers outside a transaction (summary events).
pub fn log_event(store: &mut Store, kind: &str, project: Option<&str>, who: &Ident, idem: Option<&str>, payload: &Value) -> Res<String> {
    append(&store.conn, kind, project, None, who, idem, payload)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn project_clause(store: &mut Store, project: Option<&str>, col: &str) -> Res<(String, Vec<String>)> {
    match project.filter(|p| !js::trim(p).is_empty()) {
        Some(p) => {
            let v = store.project_variants(p)?;
            let ph = vec!["?"; v.len()].join(",");
            Ok((format!("AND {col} IN ({ph})"), v))
        }
        None => Ok((String::new(), vec![])),
    }
}

fn str_arg(a: &Value, k: &str) -> Option<String> {
    a.get(k).and_then(Value::as_str).map(str::to_string).filter(|s| !js::trim(s).is_empty())
}

fn redact(s: Option<String>) -> Option<String> {
    s.map(|t| crate::redact::redact_secrets(&t).text)
}

fn wants_json(a: &Value) -> bool {
    a.get("format").and_then(Value::as_str) == Some("json")
}

/// Periodic audit (daemon thread): log each new flag once a day.
pub fn audit_tick(store: &mut Store) -> Res<usize> {
    let flags = items::audit(store, None)?;
    let day_ago = now_ms() - 86_400_000;
    let mut logged = 0;
    for f in flags {
        let subject = format!("audit:{}:{}", f.item, f.flag);
        let seen: bool = store
            .conn
            .query_row(
                "SELECT 1 FROM events WHERE type = 'audit.flag' AND subject = ? AND ts > ? LIMIT 1",
                params![subject, day_ago],
                |_| Ok(true),
            )
            .optional()
            .map_err(e)?
            .unwrap_or(false);
        if !seen {
            append(&store.conn, "audit.flag", None, Some(&subject), &Ident::default(), None, &json!({ "item": f.item, "flag": f.flag, "line": f.line }))?;
            logged += 1;
        }
    }
    Ok(logged)
}

// ---------------------------------------------------------------------------
// Live board
// ---------------------------------------------------------------------------

fn ttl_ms(conn: &Connection) -> i64 {
    meta_num(conn, "now_ttl_minutes", 15) * 60_000
}

/// Record that a session is alive (every tool call, and the daemon link).
pub fn touch(conn: &Connection, who: &Ident, project: Option<&str>) -> Res<()> {
    let Some(session) = &who.session else { return Ok(()) };
    let now = now_ms();
    let ttl = ttl_ms(conn);
    conn.execute(
        "INSERT INTO now_sessions (session, parent, agent, app, project, task, cwd, pid, started_at, last_seen, expires_at)
         VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?)
         ON CONFLICT(session) DO UPDATE SET
           parent = COALESCE(excluded.parent, parent), agent = COALESCE(excluded.agent, agent),
           app = COALESCE(excluded.app, app), project = COALESCE(excluded.project, project),
           cwd = COALESCE(excluded.cwd, cwd), pid = COALESCE(excluded.pid, pid),
           last_seen = excluded.last_seen, expires_at = excluded.expires_at",
        params![session, who.parent, who.agent, who.app, project, who.cwd, who.pid, now, now, now + ttl],
    )
    .map(|_| ())
    .map_err(e)
}

/// A session's daemon link closed: it leaves the board now.
pub fn leave(conn: &Connection, who: &Ident) -> Res<()> {
    if let Some(s) = &who.session {
        conn.execute("UPDATE now_sessions SET expires_at = ? WHERE session = ?", params![now_ms(), s])
            .map_err(e)?;
    }
    Ok(())
}

#[derive(Debug, serde::Serialize)]
pub struct SessionRow {
    pub session: String,
    pub parent: Option<String>,
    pub agent: Option<String>,
    pub project: Option<String>,
    pub task: Option<String>,
    pub last_seen: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct NoteRow {
    pub id: String,
    pub kind: String,
    pub project: Option<String>,
    pub from_session: Option<String>,
    pub from_agent: Option<String>,
    pub to_session: Option<String>,
    pub text: String,
    pub status: String,
    pub created_at: i64,
}

fn live_sessions(store: &mut Store, project: Option<&str>) -> Res<Vec<SessionRow>> {
    let (pc, params) = project_clause(store, project, "project")?;
    let sql = format!(
        "SELECT session, parent, agent, project, task, last_seen FROM now_sessions
         WHERE expires_at > {} {pc} ORDER BY last_seen DESC LIMIT 50",
        now_ms()
    );
    let mut st = store.conn.prepare(&sql).map_err(e)?;
    let rows = st
        .query_map(rusqlite::params_from_iter(params), |r| {
            Ok(SessionRow {
                session: r.get(0)?,
                parent: r.get(1)?,
                agent: r.get(2)?,
                project: r.get(3)?,
                task: r.get(4)?,
                last_seen: r.get(5)?,
            })
        })
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows)
}

fn open_notes(store: &mut Store, project: Option<&str>) -> Res<Vec<NoteRow>> {
    let (pc, params) = project_clause(store, project, "project")?;
    let sql = format!(
        "SELECT id, kind, project, from_session, from_agent, to_session, text, status, created_at
         FROM now_notes WHERE status = 'open' {pc} ORDER BY created_at DESC LIMIT 50"
    );
    let mut st = store.conn.prepare(&sql).map_err(e)?;
    let rows = st
        .query_map(rusqlite::params_from_iter(params), |r| {
            Ok(NoteRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                project: r.get(2)?,
                from_session: r.get(3)?,
                from_agent: r.get(4)?,
                to_session: r.get(5)?,
                text: r.get(6)?,
                status: r.get(7)?,
                created_at: r.get(8)?,
            })
        })
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows)
}

fn note_short(id: &str) -> String {
    id.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect()
}

fn session_line(s: &SessionRow, now: i64) -> String {
    format!(
        "- {} {}{}: {} ({} ago)",
        s.agent.as_deref().unwrap_or("agent"),
        short_session(&s.session),
        s.project.as_deref().map(|p| format!(" [{p}]")).unwrap_or_default(),
        s.task.as_deref().map(|t| clip(t, 140)).unwrap_or_else(|| "active".into()),
        age(s.last_seen, now)
    )
}

fn note_line(n: &NoteRow, now: i64) -> String {
    format!(
        "- {} N{} from {}{}: {} ({} ago)",
        n.kind,
        note_short(&n.id),
        n.from_agent.as_deref().unwrap_or("agent"),
        n.to_session.as_deref().map(|t| format!(" to {}", short_session(t))).unwrap_or_default(),
        clip(&n.text, 160),
        age(n.created_at, now)
    )
}

pub fn brain_now(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let project = str_arg(a, "project");
    brain.touch(who, project.as_deref());
    let mut store = brain.reader();
    let sessions = live_sessions(&mut store, project.as_deref())?;
    let notes = open_notes(&mut store, project.as_deref())?;
    let flags = items::audit(&mut store, project.as_deref())?;
    let tasks = items::list_kind(&mut store, "task", project.as_deref(), &["working", "needs", "blocked", "open"], 30)?;
    let open = items::list_kind(&mut store, "decision", project.as_deref(), &items::DECISION_OPEN, 30)?;
    let asks = items::list_kind(&mut store, "ask", project.as_deref(), &["open"], 30)?;
    if wants_json(a) {
        return Ok(json!({ "sessions": sessions, "notes": notes, "audit": flags, "tasks": tasks, "open_decisions": open, "open_asks": asks }).to_string());
    }
    let now = now_ms();
    let mut out = Vec::new();
    if !flags.is_empty() {
        out.push("Needs attention (self-audit):".to_string());
        out.extend(flags.iter().map(|f| f.line.clone()));
    }
    out.push(format!("Live sessions ({}):", sessions.len()));
    out.extend(sessions.iter().map(|s| session_line(s, now)));
    for (head, rows) in [("In progress:", &tasks), ("Open approvals:", &open), ("Open asks:", &asks)] {
        if !rows.is_empty() {
            out.push(head.into());
            out.extend(rows.iter().map(|d| items::line(d, now)));
        }
    }
    if !notes.is_empty() {
        out.push("Asks and handoffs between agents:".into());
        out.extend(notes.iter().map(|n| note_line(n, now)));
    }
    Ok(out.join("\n"))
}

pub fn brain_post(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let kind = str_arg(a, "kind").unwrap_or_else(|| {
        if a.get("heartbeat").and_then(Value::as_bool) == Some(true) { "heartbeat".into() } else { String::new() }
    });
    if kind.is_empty() {
        return Err("kind is required: status, ask, handoff, note, answer, done or heartbeat".into());
    }
    let text = redact(str_arg(a, "text")).unwrap_or_default();
    let project = str_arg(a, "project");
    let idem = str_arg(a, "idempotency_key");
    if kind == "heartbeat" {
        brain.touch(who, project.as_deref());
        return Ok("= alive".into());
    }
    let mut store = brain.store();
    if let Some(k) = &idem {
        if let Some(reply) = idem_reply(&store.conn, k)? {
            return Ok(reply);
        }
    }
    let project = project.map(|p| store.resolve_project(&p));
    let now = now_ms();
    store.tx(|s| {
        touch(&s.conn, who, project.as_deref())?;
        let reply = match kind.as_str() {
            "status" => {
                let session = who.session.clone().ok_or("this client has no session id")?;
                let task_text = if text.is_empty() { None } else { Some(text.clone()) };
                if let Some(t) = &task_text {
                    s.conn
                        .execute("UPDATE now_sessions SET task = ?, project = COALESCE(?, project) WHERE session = ?", params![t, project, session])
                        .map_err(e)?;
                }
                if let Some(st) = str_arg(a, "state") {
                    s.conn.execute("UPDATE now_sessions SET state = ? WHERE session = ?", params![st, session]).map_err(e)?;
                }
                // Progress, ETA or a title make this the session's current task item.
                let title = redact(str_arg(a, "title")).or(task_text.clone());
                let has_task_fields = a.get("progress").is_some() || a.get("eta").is_some() || str_arg(a, "title").is_some();
                let mut reply = format!("= status: {}", clip(&text, 200));
                if has_task_fields {
                    let current = items::session_task(&s.conn, &session)?;
                    let change = items::Change {
                        progress: a.get("progress").and_then(Value::as_i64),
                        eta: a.get("eta").and_then(|v| items::parse_eta(v, now)),
                        eta_reason: redact(str_arg(a, "eta_reason")),
                        now_doing: task_text.clone(),
                        status: match str_arg(a, "state").as_deref() {
                            Some("needs") => Some("needs".into()),
                            Some("blocked" | "stuck") => Some("blocked".into()),
                            Some("done") => Some("done".into()),
                            _ => None,
                        },
                        ..Default::default()
                    };
                    let same_title = |c: &items::Item| title.as_ref().is_none_or(|t| &c.title == t || str_arg(a, "title").is_none());
                    let (it, r) = match current.filter(same_title) {
                        Some(c) => items::apply(&s.conn, who, &c, &change, None)?,
                        None => {
                            let n = items::NewItem {
                                kind: "task".into(),
                                project: project.clone(),
                                title: title.clone().unwrap_or_else(|| "work in progress".into()),
                                status: "working".into(),
                                owner: Some(session.clone()),
                                progress: change.progress,
                                now_doing: change.now_doing.clone(),
                                eta: change.eta,
                                ..Default::default()
                            };
                            items::insert(&s.conn, who, &n, None, "")?
                        }
                    };
                    reply = format!("{reply}\n{r}");
                    let _ = it;
                }
                append(&s.conn, "now.task", project.as_deref(), Some(&format!("s:{session}")), who, idem.as_deref(), &json!({ "task": text, "reply": reply }))?;
                reply
            }
            "ask" | "handoff" | "note" => {
                if text.is_empty() {
                    return Err("text is required".into());
                }
                let id = ulid();
                s.conn
                    .execute(
                        "INSERT INTO now_notes (id, kind, project, from_session, from_agent, to_session, text, status, answer, ref, created_at, updated_at)
                         VALUES (?, ?, ?, ?, ?, ?, ?, 'open', NULL, ?, ?, ?)",
                        params![id, kind, project, who.session, who.agent, str_arg(a, "to"), text, str_arg(a, "ref"), now, now],
                    )
                    .map_err(e)?;
                let reply = format!("+ {kind} N{}: {}", note_short(&id), clip(&text, 200));
                append(&s.conn, &format!("now.{kind}"), project.as_deref(), Some(&format!("n:{id}")), who, idem.as_deref(), &json!({ "text": text, "to": str_arg(a, "to"), "reply": reply }))?;
                reply
            }
            "answer" | "done" => {
                let r = str_arg(a, "ref").ok_or("ref is required (the N id of the ask or handoff)")?;
                let suffix = r.trim_start_matches(['N', 'n']).to_uppercase();
                let id: String = s
                    .conn
                    .query_row(
                        "SELECT id FROM now_notes WHERE id = ?1 OR id LIKE '%' || ?1 ORDER BY created_at DESC LIMIT 1",
                        [&suffix],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(e)?
                    .ok_or(format!("no ask or handoff {r}"))?;
                let status = if kind == "answer" { "answered" } else { "done" };
                s.conn
                    .execute(
                        "UPDATE now_notes SET status = ?, answer = COALESCE(?, answer), updated_at = ? WHERE id = ?",
                        params![status, (!text.is_empty()).then_some(text.clone()), now, id],
                    )
                    .map_err(e)?;
                let reply = format!("~ N{} {status}", note_short(&id));
                append(&s.conn, &format!("now.{kind}"), project.as_deref(), Some(&format!("n:{id}")), who, idem.as_deref(), &json!({ "text": text, "reply": reply }))?;
                reply
            }
            other => return Err(format!("unknown kind {other}; use status, ask, handoff, note, answer, done or heartbeat")),
        };
        Ok(reply)
    })
}

// ---------------------------------------------------------------------------
// The block memory_resume puts on top
// ---------------------------------------------------------------------------

/// Lines for the top of memory_resume, packed into `budget` tokens, in
/// priority order: audit flags, tasks in progress, open approvals, open
/// asks, asks and handoffs between agents, waiting suggestions, declined
/// ideas, live sessions. Empty when there is nothing to show.
pub fn resume_block(store: &mut Store, project: Option<&str>, who: &Ident, budget: i64) -> Res<(String, i64)> {
    let has_any: bool = store
        .conn
        .query_row("SELECT EXISTS(SELECT 1 FROM items) OR EXISTS(SELECT 1 FROM now_notes WHERE status = 'open')", [], |r| r.get(0))
        .map_err(e)?;
    let sessions = live_sessions(store, project)?;
    let others: Vec<&SessionRow> = sessions.iter().filter(|s| Some(&s.session) != who.session.as_ref()).collect();
    if !has_any && others.is_empty() {
        return Ok((String::new(), 0));
    }
    let now = now_ms();
    let notes = open_notes(store, project)?;
    let mut sections = items::resume_sections(store, project)?;
    // Agent-to-agent asks and handoffs go after the people's asks.
    sections.insert(4, ("Asks and handoffs between agents:".into(), notes.iter().map(|n| note_line(n, now)).collect()));
    sections.push(("Live board:".into(), others.iter().take(8).map(|s| session_line(s, now)).collect()));
    let (out, used) = items::pack_sections(sections, budget);
    if out.is_empty() {
        return Ok((String::new(), 0));
    }
    Ok((format!("{}\n\n", out.join("\n")), used))
}

/// Tool dispatch for everything that is not a v1 memory tool.
pub fn call(brain: &Brain, who: &Ident, name: &str, args: &Value) -> Res<String> {
    match name {
        "decision_suggest" => items::decision_suggest(brain, who, args),
        "decision_set_status" => items::decision_set_status(brain, who, args),
        "decision_list" => items::item_list(brain, who, args, Some("decision")),
        "item_add" => items::item_add(brain, who, args),
        "item_update" => items::item_update(brain, who, args),
        "item_list" => items::item_list(brain, who, args, None),
        "brain_now" => brain_now(brain, who, args),
        "brain_post" => brain_post(brain, who, args),
        other => Err(format!("MCP error -32602: Tool {other} not found")),
    }
}

/// Serializes the daemon's periodic jobs with tool calls.
pub static JOBS: Mutex<()> = Mutex::new(());
