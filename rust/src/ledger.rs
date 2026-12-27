//! The v2 additions on the shared schema (see SCHEMA.md): the append-only
//! event log, the decision tracker (suggestions, approvals, releases), the
//! live board (who is working on what, asks, handoffs) and the self-audit
//! that puts stuck items at the top of every resume.

use crate::format::clip;
use crate::js::{self, estimate_tokens, now_ms};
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

fn short_session(s: &str) -> String {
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
CREATE TABLE IF NOT EXISTS decisions (
  id            TEXT PRIMARY KEY,
  num           INTEGER NOT NULL UNIQUE,
  project       TEXT,
  title         TEXT NOT NULL,
  detail        TEXT,
  status        TEXT NOT NULL,
  reason        TEXT,
  source        TEXT,
  suggested_by  TEXT,
  decided_by    TEXT,
  owner         TEXT,
  release       TEXT,
  evidence      TEXT,
  superseded_by TEXT,
  agent TEXT, app TEXT, session TEXT, parent TEXT,
  embedding     BLOB,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  status_at     INTEGER NOT NULL,
  decided_at    INTEGER
);
CREATE INDEX IF NOT EXISTS idx_decisions_project_status ON decisions(project, status);
CREATE TABLE IF NOT EXISTS now_sessions (
  session TEXT PRIMARY KEY, parent TEXT, agent TEXT, app TEXT,
  project TEXT, task TEXT, cwd TEXT, pid INTEGER,
  started_at INTEGER NOT NULL, last_seen INTEGER NOT NULL, expires_at INTEGER NOT NULL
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
    .map_err(e)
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

fn meta_num(conn: &Connection, key: &str, default: i64) -> i64 {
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
// Decisions
// ---------------------------------------------------------------------------

pub const STATUSES: [&str; 9] = [
    "suggested", "approved", "declined", "superseded", "building", "in_release", "live", "verified",
    "parked",
];
const OPEN: [&str; 4] = ["approved", "building", "in_release", "live"];

#[derive(Clone, Debug, serde::Serialize)]
pub struct Decision {
    pub id: String,
    pub num: i64,
    pub project: Option<String>,
    pub title: String,
    pub detail: Option<String>,
    pub status: String,
    pub reason: Option<String>,
    pub source: Option<String>,
    pub suggested_by: Option<String>,
    pub decided_by: Option<String>,
    pub owner: Option<String>,
    pub release: Option<String>,
    pub evidence: Option<String>,
    pub superseded_by: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub status_at: i64,
    pub decided_at: Option<i64>,
}

const DEC_COLS: &str = "id, num, project, title, detail, status, reason, source, suggested_by, decided_by, owner, release, evidence, superseded_by, created_at, updated_at, status_at, decided_at";

fn row_to_decision(r: &rusqlite::Row) -> rusqlite::Result<Decision> {
    Ok(Decision {
        id: r.get(0)?,
        num: r.get(1)?,
        project: r.get(2)?,
        title: r.get(3)?,
        detail: r.get(4)?,
        status: r.get(5)?,
        reason: r.get(6)?,
        source: r.get(7)?,
        suggested_by: r.get(8)?,
        decided_by: r.get(9)?,
        owner: r.get(10)?,
        release: r.get(11)?,
        evidence: r.get(12)?,
        superseded_by: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
        status_at: r.get(16)?,
        decided_at: r.get(17)?,
    })
}

fn age(ms: i64, now: i64) -> String {
    let m = (now - ms).max(0) / 60_000;
    if m < 60 {
        format!("{m}m")
    } else if m < 48 * 60 {
        format!("{}h", m / 60)
    } else {
        format!("{}d", m / (24 * 60))
    }
}

fn day(ms: i64) -> String {
    // Civil date (UTC) from epoch ms, without a date crate.
    let days = ms.div_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{d} {}", months[(m - 1) as usize])
}

fn decision_line(d: &Decision, now: i64) -> String {
    let mut extra = Vec::new();
    if let Some(o) = &d.owner {
        extra.push(format!("owner {}", short_session(o)));
    }
    if let Some(r) = &d.release {
        extra.push(format!("release {}", clip(r, 40)));
    }
    let extra = if extra.is_empty() { String::new() } else { format!(" ({})", extra.join(", ")) };
    format!("- D{} [{} {}] {}{}", d.num, d.status, age(d.status_at, now), clip(&d.title, 160), extra)
}

/// Resolve "D12", "12" or a ULID to a decision.
pub fn find_decision(conn: &Connection, id: &str) -> Res<Option<Decision>> {
    let t = js::trim(id);
    let num = t.trim_start_matches(['D', 'd']).parse::<i64>().ok();
    let sql = format!("SELECT {DEC_COLS} FROM decisions WHERE id = ?1 OR num = ?2");
    conn.query_row(&sql, params![t, num.unwrap_or(-1)], row_to_decision)
        .optional()
        .map_err(e)
}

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

pub fn list_decisions(store: &mut Store, project: Option<&str>, statuses: &[&str], limit: i64) -> Res<Vec<Decision>> {
    let (pc, mut params) = project_clause(store, project, "project")?;
    let st = statuses.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT {DEC_COLS} FROM decisions WHERE status IN ({st}) {pc} ORDER BY status_at DESC LIMIT {limit}"
    );
    let mut stmt = store.conn.prepare(&sql).map_err(e)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.drain(..)), row_to_decision)
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows)
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    let (mut dot, mut na, mut nb) = (0f64, 0f64, 0f64);
    for (x, y) in a.iter().zip(b) {
        dot += (*x as f64) * (*y as f64);
        na += (*x as f64) * (*x as f64);
        nb += (*y as f64) * (*y as f64);
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// Declined items similar to `vec` (so nobody re-proposes them).
fn similar_declined(conn: &Connection, vec: &[f32], min: f64) -> Res<Vec<(Decision, f64)>> {
    let sql = format!("SELECT {DEC_COLS}, embedding FROM decisions WHERE status = 'declined' AND embedding IS NOT NULL");
    let mut stmt = conn.prepare(&sql).map_err(e)?;
    let mut out = Vec::new();
    let rows = stmt
        .query_map([], |r| Ok((row_to_decision(r)?, r.get::<_, Vec<u8>>(18)?)))
        .map_err(e)?;
    for row in rows {
        let (d, blob) = row.map_err(e)?;
        let c = cosine(vec, &crate::embed::from_blob(&blob));
        if c >= min {
            out.push((d, c));
        }
    }
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(out)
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

/// Similarity above which a new suggestion is "the same idea" as a declined one.
pub const DECLINED_SIM: f64 = 0.82;

pub fn decision_suggest(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let title = redact(str_arg(a, "title")).ok_or("title is required")?;
    let status = str_arg(a, "status").unwrap_or_else(|| "suggested".into());
    if !STATUSES.contains(&status.as_str()) {
        return Err(format!("unknown status {status}; use one of {}", STATUSES.join(", ")));
    }
    if matches!(status.as_str(), "declined" | "parked" | "superseded") && str_arg(a, "reason").is_none() {
        return Err(format!("status {status} needs a reason"));
    }
    let idem = str_arg(a, "idempotency_key");
    if let Some(k) = &idem {
        if let Some(reply) = idem_reply(&brain.store().conn, k)? {
            return Ok(reply);
        }
    }
    let vec = brain.embed_doc_primary(&title)?;
    let mut store = brain.store();
    let project = match str_arg(a, "project") {
        Some(p) => Some(store.resolve_project(&p)),
        None => None,
    };
    let similar = similar_declined(&store.conn, &vec, DECLINED_SIM)?;
    let now = now_ms();
    let reply = store.tx(|s| {
        let num: i64 = s
            .conn
            .query_row("SELECT COALESCE(MAX(num), 0) + 1 FROM decisions", [], |r| r.get(0))
            .map_err(e)?;
        let id = ulid();
        let decided = matches!(status.as_str(), "approved" | "declined");
        let suggested_by = str_arg(a, "suggested_by").or_else(|| Some(who.label()));
        s.conn
            .execute(
                &format!(
                    "INSERT INTO decisions ({DEC_COLS}, agent, app, session, parent, embedding)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
                ),
                params![
                    id,
                    num,
                    project,
                    title,
                    redact(str_arg(a, "detail")),
                    status,
                    redact(str_arg(a, "reason")),
                    redact(str_arg(a, "source")),
                    suggested_by,
                    str_arg(a, "decided_by"),
                    str_arg(a, "owner"),
                    str_arg(a, "release"),
                    redact(str_arg(a, "evidence")),
                    Option::<String>::None,
                    now,
                    now,
                    now,
                    if decided { Some(now) } else { None },
                    who.agent,
                    who.app,
                    who.session,
                    who.parent,
                    crate::embed::to_blob(&vec),
                ],
            )
            .map_err(e)?;
        let mut reply = format!("+ D{num} [{status}] {}", clip(&title, 200));
        if let Some((d, c)) = similar.first() {
            reply.push_str(&format!(
                "\nHeads up: this looks like D{} \"{}\", declined {}{} (similarity {:.2}).",
                d.num,
                clip(&d.title, 120),
                day(d.status_at),
                d.reason.as_ref().map(|r| format!(": {}", clip(r, 160))).unwrap_or_default(),
                c
            ));
        }
        append(
            &s.conn,
            "decision.create",
            project.as_deref(),
            Some(&format!("d:{id}")),
            who,
            idem.as_deref(),
            &json!({ "num": num, "title": title, "status": status, "reply": reply }),
        )?;
        Ok(reply)
    })?;
    Ok(reply)
}

pub fn decision_set_status(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let id = str_arg(a, "id").ok_or("id is required (for example D12)")?;
    let status = str_arg(a, "status").ok_or("status is required")?;
    if !STATUSES.contains(&status.as_str()) {
        return Err(format!("unknown status {status}; use one of {}", STATUSES.join(", ")));
    }
    let reason = redact(str_arg(a, "reason"));
    if matches!(status.as_str(), "declined" | "parked" | "superseded") && reason.is_none() {
        return Err(format!("status {status} needs a reason"));
    }
    let idem = str_arg(a, "idempotency_key");
    let mut store = brain.store();
    if let Some(k) = &idem {
        if let Some(reply) = idem_reply(&store.conn, k)? {
            return Ok(reply);
        }
    }
    store.tx(|s| {
        let d = find_decision(&s.conn, &id)?.ok_or(format!("no decision {id}"))?;
        let now = now_ms();
        let owner = str_arg(a, "owner").or(d.owner.clone()).or_else(|| {
            // Whoever starts building owns it unless told otherwise.
            (status == "building").then(|| who.session.clone()).flatten()
        });
        let decided = matches!(status.as_str(), "approved" | "declined");
        let superseded_by = match str_arg(a, "superseded_by") {
            Some(x) => find_decision(&s.conn, &x)?.map(|d| d.id),
            None => d.superseded_by.clone(),
        };
        s.conn
            .execute(
                "UPDATE decisions SET status = ?, reason = COALESCE(?, reason), owner = ?,
                   release = COALESCE(?, release), evidence = COALESCE(?, evidence),
                   decided_by = COALESCE(?, decided_by), superseded_by = ?,
                   updated_at = ?, status_at = CASE WHEN status = ? THEN status_at ELSE ? END,
                   decided_at = CASE WHEN ? THEN ? ELSE decided_at END
                 WHERE id = ?",
                params![
                    status,
                    reason,
                    owner,
                    str_arg(a, "release"),
                    redact(str_arg(a, "evidence")),
                    str_arg(a, "decided_by"),
                    superseded_by,
                    now,
                    status,
                    now,
                    decided,
                    now,
                    d.id
                ],
            )
            .map_err(e)?;
        let nd = find_decision(&s.conn, &d.id)?.ok_or("decision vanished")?;
        let reply = format!("~ D{} {} -> {}: {}", nd.num, d.status, nd.status, clip(&nd.title, 200));
        append(
            &s.conn,
            "decision.status",
            nd.project.as_deref(),
            Some(&format!("d:{}", nd.id)),
            who,
            idem.as_deref(),
            &json!({
                "num": nd.num, "from": d.status, "to": nd.status, "reason": reason,
                "release": nd.release, "evidence": nd.evidence, "owner": nd.owner, "reply": reply
            }),
        )?;
        Ok(reply)
    })
}

fn parse_status_filter(f: Option<&str>) -> Vec<&'static str> {
    match f.unwrap_or("open") {
        "open" => OPEN.to_vec(),
        "waiting" => vec!["suggested"],
        "all" => STATUSES.to_vec(),
        s => STATUSES.iter().copied().filter(|x| *x == s).collect(),
    }
}

pub fn decision_list(brain: &Brain, _who: &Ident, a: &Value) -> Res<String> {
    let project = str_arg(a, "project");
    let filter = str_arg(a, "status");
    let statuses = parse_status_filter(filter.as_deref());
    if statuses.is_empty() {
        return Err(format!("unknown status filter; use open, waiting, all or one of {}", STATUSES.join(", ")));
    }
    let limit = a.get("limit").and_then(Value::as_i64).unwrap_or(30).clamp(1, 200);
    let rows = list_decisions(&mut brain.reader(), project.as_deref(), &statuses, limit)?;
    if wants_json(a) {
        return Ok(json!({ "decisions": rows }).to_string());
    }
    if rows.is_empty() {
        return Ok(format!("No {} decisions.", filter.as_deref().unwrap_or("open")));
    }
    let now = now_ms();
    Ok(rows
        .iter()
        .map(|d| {
            let mut l = decision_line(d, now);
            if let Some(r) = &d.reason {
                l.push_str(&format!(": {}", clip(r, 160)));
            }
            l
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

// ---------------------------------------------------------------------------
// Self-audit
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, serde::Serialize)]
pub struct Flag {
    pub decision: i64,
    pub flag: &'static str,
    pub line: String,
}

pub fn audit(store: &mut Store, project: Option<&str>) -> Res<Vec<Flag>> {
    let now = now_ms();
    let h = 3_600_000i64;
    let approved_h = meta_num(&store.conn, "audit_approved_hours", 48);
    let building_h = meta_num(&store.conn, "audit_building_hours", 24);
    let owner_h = meta_num(&store.conn, "audit_owner_hours", 2);
    let waiting_h = meta_num(&store.conn, "audit_waiting_hours", 24);
    let rows = list_decisions(store, project, &["suggested", "approved", "building", "in_release"], 500)?;
    let mut flags = Vec::new();
    for d in &rows {
        let t = clip(&d.title, 140);
        match d.status.as_str() {
            "suggested" if now - d.created_at > waiting_h * h => flags.push(Flag {
                decision: d.num,
                flag: "waiting",
                line: format!("- D{} waiting on a decision for {}: {t}", d.num, age(d.created_at, now)),
            }),
            "approved" | "building" | "in_release" => {
                let since = d.decided_at.unwrap_or(d.created_at);
                if now - since > approved_h * h {
                    flags.push(Flag {
                        decision: d.num,
                        flag: "not_live",
                        line: format!("- D{} approved {} ago, still {}, not live: {t}", d.num, age(since, now), d.status),
                    });
                } else if d.status == "building" && now - d.status_at > building_h * h {
                    flags.push(Flag {
                        decision: d.num,
                        flag: "stuck",
                        line: format!("- D{} stuck in building for {}: {t}", d.num, age(d.status_at, now)),
                    });
                }
                if d.owner.is_none() && now - d.status_at > owner_h * h {
                    flags.push(Flag {
                        decision: d.num,
                        flag: "no_owner",
                        line: format!("- D{} has no owner ({} {}): {t}", d.num, d.status, age(d.status_at, now)),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(flags)
}

/// Periodic audit (daemon thread): log each new flag once a day.
pub fn audit_tick(store: &mut Store) -> Res<usize> {
    let flags = audit(store, None)?;
    let day_ago = now_ms() - 86_400_000;
    let mut logged = 0;
    for f in flags {
        let subject = format!("audit:D{}:{}", f.decision, f.flag);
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
            append(&store.conn, "audit.flag", None, Some(&subject), &Ident::default(), None, &json!({ "line": f.line }))?;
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
    let flags = audit(&mut store, project.as_deref())?;
    let open = list_decisions(&mut store, project.as_deref(), &OPEN, 50)?;
    if wants_json(a) {
        return Ok(json!({ "sessions": sessions, "notes": notes, "audit": flags, "open_decisions": open }).to_string());
    }
    let now = now_ms();
    let mut out = Vec::new();
    if !flags.is_empty() {
        out.push("Needs attention (self-audit):".to_string());
        out.extend(flags.iter().map(|f| f.line.clone()));
    }
    out.push(format!("Live sessions ({}):", sessions.len()));
    out.extend(sessions.iter().map(|s| session_line(s, now)));
    if !notes.is_empty() {
        out.push("Open asks and handoffs:".into());
        out.extend(notes.iter().map(|n| note_line(n, now)));
    }
    if !open.is_empty() {
        out.push("Open approvals:".into());
        out.extend(open.iter().map(|d| decision_line(d, now)));
    }
    Ok(out.join("\n"))
}

pub fn brain_post(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let kind = str_arg(a, "kind").ok_or("kind is required: status, ask, handoff, answer or done")?;
    let text = redact(str_arg(a, "text")).unwrap_or_default();
    let project = str_arg(a, "project");
    let idem = str_arg(a, "idempotency_key");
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
                s.conn
                    .execute("UPDATE now_sessions SET task = ?, project = COALESCE(?, project) WHERE session = ?", params![text, project, session])
                    .map_err(e)?;
                let reply = format!("= status: {}", clip(&text, 200));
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
            other => return Err(format!("unknown kind {other}; use status, ask, handoff, note, answer or done")),
        };
        Ok(reply)
    })
}

// ---------------------------------------------------------------------------
// The block memory_resume puts on top
// ---------------------------------------------------------------------------

/// Lines for the top of memory_resume, packed into `budget` tokens, in
/// priority order: audit flags, open approvals, asks and handoffs, waiting
/// suggestions, declined ideas, live sessions. Empty when there is nothing.
pub fn resume_block(store: &mut Store, project: Option<&str>, who: &Ident, budget: i64) -> Res<(String, i64)> {
    let has_any: bool = store
        .conn
        .query_row("SELECT EXISTS(SELECT 1 FROM decisions) OR EXISTS(SELECT 1 FROM now_notes WHERE status = 'open')", [], |r| r.get(0))
        .map_err(e)?;
    let sessions = live_sessions(store, project)?;
    let others: Vec<&SessionRow> = sessions
        .iter()
        .filter(|s| Some(&s.session) != who.session.as_ref())
        .collect();
    if !has_any && others.is_empty() {
        return Ok((String::new(), 0));
    }
    let now = now_ms();
    let flags = audit(store, project)?;
    let open = list_decisions(store, project, &OPEN, 12)?;
    let waiting = list_decisions(store, project, &["suggested"], 6)?;
    let declined = list_decisions(store, project, &["declined"], 8)?;
    let notes = open_notes(store, project)?;

    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    sections.push(("Needs attention (self-audit):".into(), flags.iter().map(|f| f.line.clone()).collect()));
    sections.push(("Open approvals (not verified yet):".into(), open.iter().map(|d| decision_line(d, now)).collect()));
    sections.push(("Open asks and handoffs:".into(), notes.iter().map(|n| note_line(n, now)).collect()));
    sections.push(("Waiting on a decision:".into(), waiting.iter().map(|d| decision_line(d, now)).collect()));
    sections.push((
        "Declined, do not propose again:".into(),
        declined
            .iter()
            .map(|d| {
                format!(
                    "- D{} {}{} ({})",
                    d.num,
                    clip(&d.title, 120),
                    d.reason.as_ref().map(|r| format!(": {}", clip(r, 120))).unwrap_or_default(),
                    day(d.status_at)
                )
            })
            .collect(),
    ));
    sections.push(("Live board:".into(), others.iter().take(8).map(|s| session_line(s, now)).collect()));

    let mut out: Vec<String> = Vec::new();
    let mut used = 0i64;
    for (head, lines) in sections {
        if lines.is_empty() {
            continue;
        }
        let head_cost = estimate_tokens(&head) as i64;
        let mut taken = Vec::new();
        let mut cost = head_cost;
        for l in lines {
            let c = estimate_tokens(&l) as i64;
            if used + cost + c > budget {
                continue;
            }
            cost += c;
            taken.push(l);
        }
        if !taken.is_empty() {
            out.push(head);
            out.extend(taken);
            used += cost;
        }
    }
    if out.is_empty() {
        return Ok((String::new(), 0));
    }
    let text = format!("{}\n\n", out.join("\n"));
    Ok((text, used))
}

/// Mark "D12 is live ..." saves: an explicit decision reference plus "live"
/// moves that decision to live, with the saved text as evidence.
pub fn auto_live(store: &mut Store, who: &Ident, text: &str) -> Res<Option<String>> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(?-u:\b)D(\d{1,6})(?-u:\b)[^.\n]{0,40}?(?-u:\b)(?:is|are|went|now|has gone)\s+live(?-u:\b)").expect("auto live")
    });
    let Some(c) = re.captures(text) else { return Ok(None) };
    let num = &c[1];
    let Some(d) = find_decision(&store.conn, num)? else { return Ok(None) };
    if !matches!(d.status.as_str(), "approved" | "building" | "in_release") {
        return Ok(None);
    }
    let evidence = clip(text, 400);
    store.tx(|s| {
        let now = now_ms();
        s.conn
            .execute(
                "UPDATE decisions SET status = 'live', evidence = ?, updated_at = ?, status_at = ? WHERE id = ?",
                params![evidence, now, now, d.id],
            )
            .map_err(e)?;
        append(
            &s.conn,
            "decision.status",
            d.project.as_deref(),
            Some(&format!("d:{}", d.id)),
            who,
            None,
            &json!({ "num": d.num, "from": d.status, "to": "live", "evidence": evidence, "auto": true }),
        )?;
        Ok(Some(format!("~ D{} {} -> live (from this save)", d.num, d.status)))
    })
}

/// Tool dispatch for everything that is not a v1 memory tool.
pub fn call(brain: &Brain, who: &Ident, name: &str, args: &Value) -> Res<String> {
    match name {
        "decision_suggest" => decision_suggest(brain, who, args),
        "decision_set_status" => decision_set_status(brain, who, args),
        "decision_list" => decision_list(brain, who, args),
        "brain_now" => brain_now(brain, who, args),
        "brain_post" => brain_post(brain, who, args),
        other => Err(format!("MCP error -32602: Tool {other} not found")),
    }
}

/// Serializes the daemon's periodic jobs with tool calls.
pub static JOBS: Mutex<()> = Mutex::new(());
