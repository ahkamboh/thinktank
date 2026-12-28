//! Tracked items: decisions (suggestions and approvals through release),
//! asks (from people on Slack, Discord, mail, tickets, or between agents),
//! and tasks (work in progress). One table, one numbering (shown as D12,
//! A3, T7), progress and ETA on every item, and every change an event, so
//! the history and timeline come from the log.

use crate::format::clip;
use crate::js::{self, estimate_tokens, now_ms};
use crate::ledger::{append, idem_reply, meta_num, short_session, ulid, Ident};
use crate::store::{Res, Store};
use crate::tools::Brain;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

pub const DECISION_STATUSES: [&str; 10] = [
    "suggested", "approved", "declined", "superseded", "building", "in_release", "live", "verified", "parked", "waiting",
];
pub const ASK_STATUSES: [&str; 4] = ["open", "answered", "done", "stale"];
pub const TASK_STATUSES: [&str; 6] = ["open", "working", "needs", "blocked", "done", "dropped"];
pub const KINDS: [&str; 3] = ["decision", "ask", "task"];
/// Decisions and approvals picked up from conversations, waiting for a person
/// or agent to confirm them (see capture.rs).
pub const CAPTURE_STATUSES: [&str; 3] = ["to_confirm", "confirmed", "dismissed"];

/// Statuses that need a reason.
const NEEDS_REASON: [&str; 4] = ["declined", "parked", "superseded", "waiting"];

pub fn statuses(kind: &str) -> &'static [&'static str] {
    match kind {
        "ask" => &ASK_STATUSES,
        "task" => &TASK_STATUSES,
        "capture" => &CAPTURE_STATUSES,
        _ => &DECISION_STATUSES,
    }
}

/// Approved and not yet verified (waiting: approved, held up for a reason).
pub const DECISION_OPEN: [&str; 5] = ["approved", "waiting", "building", "in_release", "live"];

fn prefix(kind: &str) -> char {
    match kind {
        "ask" => 'A',
        "task" => 'T',
        "capture" => 'C',
        _ => 'D',
    }
}

/// Finished: nothing more will happen to it.
pub fn is_closed(kind: &str, status: &str) -> bool {
    match kind {
        "ask" => matches!(status, "answered" | "done" | "stale"),
        "task" => matches!(status, "done" | "dropped"),
        "capture" => matches!(status, "confirmed" | "dismissed"),
        _ => matches!(status, "verified" | "declined" | "superseded"),
    }
}

/// Reached its goal (sets done_at).
fn is_done(kind: &str, status: &str) -> bool {
    match kind {
        "ask" => matches!(status, "answered" | "done"),
        "task" => status == "done",
        _ => matches!(status, "live" | "verified"),
    }
}

pub fn schema(conn: &Connection) -> Res<()> {
    conn.execute_batch(
        "
CREATE TABLE IF NOT EXISTS items (
  id            TEXT PRIMARY KEY,
  num           INTEGER NOT NULL UNIQUE,
  kind          TEXT NOT NULL,
  project       TEXT,
  area          TEXT,
  title         TEXT NOT NULL,
  detail        TEXT,
  status        TEXT NOT NULL,
  reason        TEXT,
  source        TEXT,
  link          TEXT,
  from_who      TEXT,
  suggested_by  TEXT,
  decided_by    TEXT,
  owner         TEXT,
  release       TEXT,
  evidence      TEXT,
  superseded_by TEXT,
  progress      INTEGER,
  now_doing     TEXT,
  started_at    INTEGER,
  eta           INTEGER,
  done_at       INTEGER,
  last_progress_at INTEGER,
  ext_id        TEXT,
  agent TEXT, app TEXT, session TEXT, parent TEXT,
  embedding     BLOB,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  status_at     INTEGER NOT NULL,
  decided_at    INTEGER
);
CREATE INDEX IF NOT EXISTS idx_items_project ON items(project, kind, status);
CREATE INDEX IF NOT EXISTS idx_items_owner ON items(owner);
CREATE UNIQUE INDEX IF NOT EXISTS idx_items_ext ON items(ext_id) WHERE ext_id IS NOT NULL;
",
    )
    .map_err(e)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Item {
    pub id: String,
    pub num: i64,
    pub short: String,
    pub kind: String,
    pub project: Option<String>,
    pub area: Option<String>,
    pub title: String,
    pub detail: Option<String>,
    pub status: String,
    pub reason: Option<String>,
    pub source: Option<String>,
    pub link: Option<String>,
    pub from_who: Option<String>,
    pub suggested_by: Option<String>,
    pub decided_by: Option<String>,
    pub owner: Option<String>,
    pub release: Option<String>,
    pub evidence: Option<String>,
    pub superseded_by: Option<String>,
    pub progress: Option<i64>,
    pub now_doing: Option<String>,
    pub started_at: Option<i64>,
    pub eta: Option<i64>,
    pub done_at: Option<i64>,
    pub last_progress_at: Option<i64>,
    pub ext_id: Option<String>,
    pub session: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub status_at: i64,
    pub decided_at: Option<i64>,
}

pub const ITEM_COLS: &str = "id, num, kind, project, area, title, detail, status, reason, source, link, from_who, suggested_by, decided_by, owner, release, evidence, superseded_by, progress, now_doing, started_at, eta, done_at, last_progress_at, ext_id, session, created_at, updated_at, status_at, decided_at";

pub fn row_to_item(r: &rusqlite::Row) -> rusqlite::Result<Item> {
    let kind: String = r.get(2)?;
    let num: i64 = r.get(1)?;
    Ok(Item {
        id: r.get(0)?,
        num,
        short: format!("{}{num}", prefix(&kind)),
        kind,
        project: r.get(3)?,
        area: r.get(4)?,
        title: r.get(5)?,
        detail: r.get(6)?,
        status: r.get(7)?,
        reason: r.get(8)?,
        source: r.get(9)?,
        link: r.get(10)?,
        from_who: r.get(11)?,
        suggested_by: r.get(12)?,
        decided_by: r.get(13)?,
        owner: r.get(14)?,
        release: r.get(15)?,
        evidence: r.get(16)?,
        superseded_by: r.get(17)?,
        progress: r.get(18)?,
        now_doing: r.get(19)?,
        started_at: r.get(20)?,
        eta: r.get(21)?,
        done_at: r.get(22)?,
        last_progress_at: r.get(23)?,
        ext_id: r.get(24)?,
        session: r.get(25)?,
        created_at: r.get(26)?,
        updated_at: r.get(27)?,
        status_at: r.get(28)?,
        decided_at: r.get(29)?,
    })
}

pub fn age(ms: i64, now: i64) -> String {
    let m = (now - ms).max(0) / 60_000;
    if m < 60 {
        format!("{m}m")
    } else if m < 48 * 60 {
        format!("{}h", m / 60)
    } else {
        format!("{}d", m / (24 * 60))
    }
}

pub fn day(ms: i64) -> String {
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

/// "ETA in 2h", "45m late".
fn eta_text(eta: i64, now: i64) -> String {
    if eta >= now {
        format!("ETA in {}", age(now, eta))
    } else {
        format!("{} past ETA", age(eta, now))
    }
}

pub fn line(it: &Item, now: i64) -> String {
    let mut tags = vec![format!("{} {}", it.status, age(it.status_at, now))];
    if let Some(p) = it.progress {
        tags.push(format!("{p}%"));
    }
    if let (Some(eta), false) = (it.eta, is_closed(&it.kind, &it.status)) {
        tags.push(eta_text(eta, now));
    }
    let mut extra = Vec::new();
    if let Some(f) = &it.from_who {
        extra.push(format!("from {}", clip(f, 30)));
    }
    if let Some(o) = &it.owner {
        extra.push(format!("owner {}", if o.starts_with("local_") { short_session(o) } else { clip(o, 30) }));
    }
    if let Some(r) = &it.release {
        extra.push(format!("release {}", clip(r, 40)));
    }
    if let Some(n) = &it.now_doing {
        extra.push(format!("now: {}", clip(n, 60)));
    }
    let extra = if extra.is_empty() { String::new() } else { format!(" ({})", extra.join(", ")) };
    format!("- {} [{}] {}{}", it.short, tags.join(", "), clip(&it.title, 160), extra)
}

/// Resolve "D12", "a3", "12", a ULID or an importer id.
pub fn find(conn: &Connection, id: &str) -> Res<Option<Item>> {
    let t = js::trim(id);
    let num = t.trim_start_matches(['D', 'd', 'A', 'a', 'T', 't', 'C', 'c']).parse::<i64>().ok().unwrap_or(-1);
    conn.query_row(
        &format!("SELECT {ITEM_COLS} FROM items WHERE id = ?1 OR num = ?2 OR ext_id = ?1"),
        params![t, num],
        row_to_item,
    )
    .optional()
    .map_err(e)
}

/// Filtered list, newest status change first, with offset paging.
pub struct Filter<'a> {
    pub kind: Option<&'a str>,
    pub project: Option<&'a str>,
    pub statuses: Vec<&'a str>,
    pub owner: Option<&'a str>,
    pub area: Option<&'a str>,
    /// Any of these areas (on top of `area`); empty means no area filter.
    pub areas: Vec<&'a str>,
    pub limit: i64,
    pub offset: i64,
}

pub fn list(store: &mut Store, f: &Filter) -> Res<Vec<Item>> {
    let mut clauses: Vec<String> = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    if let Some(k) = f.kind {
        clauses.push("kind = ?".into());
        binds.push(k.to_string());
    }
    if !f.statuses.is_empty() {
        clauses.push(format!(
            "status IN ({})",
            f.statuses.iter().map(|s| format!("'{}'", s.replace('\'', ""))).collect::<Vec<_>>().join(",")
        ));
    }
    if let Some(p) = f.project.filter(|p| !js::trim(p).is_empty()) {
        let v = store.project_variants(p)?;
        clauses.push(format!("project IN ({})", vec!["?"; v.len()].join(",")));
        binds.extend(v);
    }
    if let Some(o) = f.owner {
        clauses.push("owner = ?".into());
        binds.push(o.to_string());
    }
    if let Some(a) = f.area {
        clauses.push("area = ?".into());
        binds.push(a.to_string());
    }
    if !f.areas.is_empty() {
        clauses.push(format!("area IN ({})", vec!["?"; f.areas.len()].join(",")));
        binds.extend(f.areas.iter().map(|a| a.to_string()));
    }
    let wh = if clauses.is_empty() { "1 = 1".to_string() } else { clauses.join(" AND ") };
    let sql = format!(
        "SELECT {ITEM_COLS} FROM items WHERE {wh} ORDER BY status_at DESC, num DESC LIMIT {} OFFSET {}",
        f.limit.clamp(1, 500),
        f.offset.max(0)
    );
    let mut stmt = store.conn.prepare_cached(&sql).map_err(e)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(binds), row_to_item)
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows)
}

pub fn list_kind(store: &mut Store, kind: &str, project: Option<&str>, statuses: &[&str], limit: i64) -> Res<Vec<Item>> {
    list(store, &Filter { kind: Some(kind), project, statuses: statuses.to_vec(), owner: None, area: None, areas: Vec::new(), limit, offset: 0 })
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

/// Local UTC offset in ms (for ETAs written without a zone).
pub fn local_offset_ms(at_ms: i64) -> i64 {
    #[cfg(unix)]
    {
        let t: libc::time_t = (at_ms / 1000) as libc::time_t;
        // SAFETY: localtime_r writes only into the struct we pass.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { !libc::localtime_r(&t, &mut tm).is_null() } {
            return tm.tm_gmtoff as i64 * 1000;
        }
        0
    }
    #[cfg(not(unix))]
    {
        let _ = at_ms;
        0
    }
}

/// Parse an ETA: epoch ms, "90m", "2h", "1d", or an ISO time
/// ("2026-12-27T20:30", "2026-12-27 20:30:00+05:00", "...Z").
pub fn parse_eta(v: &Value, now: i64) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(if n < 100_000 { now + n * 60_000 } else { n });
    }
    let s = js::trim(v.as_str()?);
    let rel = |num: &str, unit: i64| num.trim().parse::<f64>().ok().map(|x| now + (x * unit as f64) as i64);
    if let Some(x) = s.strip_suffix('m').filter(|x| !x.contains('-')) {
        return rel(x, 60_000);
    }
    if let Some(x) = s.strip_suffix('h') {
        return rel(x, 3_600_000);
    }
    if let Some(x) = s.strip_suffix('d').filter(|x| !x.contains('-')) {
        return rel(x, 86_400_000);
    }
    let num = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi) = (num(11, 13).unwrap_or(0), num(14, 16).unwrap_or(0));
    let se = if s.get(16..17) == Some(":") { num(17, 19).unwrap_or(0) } else { 0 };
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let naive = (days * 86_400 + h * 3600 + mi * 60 + se) * 1000;
    let rest = s.get(16..).unwrap_or("");
    let zone = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == ':' || c == '.');
    let off = if zone.starts_with('Z') {
        0
    } else if let Some(z) = zone.strip_prefix('+').or_else(|| zone.strip_prefix('-')) {
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let hh = z.get(0..2).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
        let mm = z.get(3..5).or_else(|| z.get(2..4)).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
        sign * (hh * 3600 + mm * 60) * 1000
    } else {
        local_offset_ms(naive)
    };
    Some(naive - off)
}

/// Similarity above which a new suggestion is "the same idea" as a declined one.
pub const DECLINED_SIM: f64 = 0.82;

pub fn cosine(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() {
        return 0.0;
    }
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

fn similar_declined(conn: &Connection, vec: &[f32], min: f64) -> Res<Vec<(Item, f64)>> {
    let sql = format!("SELECT {ITEM_COLS}, embedding FROM items WHERE kind = 'decision' AND status = 'declined' AND embedding IS NOT NULL");
    let mut stmt = conn.prepare(&sql).map_err(e)?;
    let n = ITEM_COLS.split(',').count();
    let rows = stmt.query_map([], |r| Ok((row_to_item(r)?, r.get::<_, Vec<u8>>(n)?))).map_err(e)?;
    let mut out = Vec::new();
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

/// Fields for a new item.
#[derive(Default)]
pub struct NewItem {
    pub kind: String,
    pub project: Option<String>,
    pub area: Option<String>,
    pub title: String,
    pub detail: Option<String>,
    pub status: String,
    pub reason: Option<String>,
    pub source: Option<String>,
    pub link: Option<String>,
    pub from_who: Option<String>,
    pub suggested_by: Option<String>,
    pub decided_by: Option<String>,
    pub owner: Option<String>,
    pub release: Option<String>,
    pub evidence: Option<String>,
    pub superseded_by: Option<String>,
    pub progress: Option<i64>,
    pub now_doing: Option<String>,
    pub eta: Option<i64>,
    pub ext_id: Option<String>,
    pub embedding: Option<Vec<u8>>,
    pub created_at: Option<i64>,
    pub decided_at: Option<i64>,
    pub updated_at: Option<i64>,
}

/// Insert an item (caller holds the transaction) and log `item.create`.
pub fn insert(conn: &Connection, who: &Ident, n: &NewItem, idem: Option<&str>, reply_extra: &str) -> Res<(Item, String)> {
    let now = now_ms();
    let num: i64 = conn
        .query_row("SELECT COALESCE(MAX(num), 0) + 1 FROM items", [], |r| r.get(0))
        .map_err(e)?;
    let id = ulid();
    let created = n.created_at.unwrap_or(now);
    let decided = n.decided_at.or_else(|| matches!(n.status.as_str(), "approved" | "declined").then_some(now));
    // Imported rows keep their own times; new ones start now.
    let when = n.updated_at.unwrap_or(now);
    let started = (n.progress.unwrap_or(0) > 0 || matches!(n.status.as_str(), "working" | "building")).then_some(when);
    let done = is_done(&n.kind, &n.status).then_some(when);
    conn.execute(
        &format!(
            "INSERT INTO items ({ITEM_COLS}, agent, app, parent, embedding)
             VALUES ({})",
            vec!["?"; ITEM_COLS.split(',').count() + 4].join(",")
        ),
        params![
            id, num, n.kind, n.project, n.area, n.title, n.detail, n.status, n.reason, n.source, n.link, n.from_who,
            n.suggested_by, n.decided_by, n.owner, n.release, n.evidence, n.superseded_by, n.progress, n.now_doing,
            started, n.eta, done, n.progress.map(|_| now), n.ext_id, who.session, created,
            n.updated_at.unwrap_or(now), n.updated_at.unwrap_or(now), decided, who.agent, who.app, who.parent, n.embedding
        ],
    )
    .map_err(e)?;
    let it = find(conn, &id)?.ok_or("inserted item vanished")?;
    let mut reply = format!("+ {} [{}] {}", it.short, it.status, clip(&it.title, 200));
    reply.push_str(reply_extra);
    append(
        conn,
        "item.create",
        it.project.as_deref(),
        Some(&format!("i:{}", it.id)),
        who,
        idem,
        &json!({ "short": it.short, "kind": it.kind, "title": it.title, "status": it.status, "owner": it.owner,
                 "eta": it.eta, "progress": it.progress, "ext_id": it.ext_id, "reply": reply }),
    )?;
    Ok((it, reply))
}

/// Changes to an existing item.
#[derive(Default, Debug)]
pub struct Change {
    pub status: Option<String>,
    pub reason: Option<String>,
    pub owner: Option<String>,
    pub release: Option<String>,
    pub evidence: Option<String>,
    pub decided_by: Option<String>,
    pub superseded_by: Option<String>,
    pub progress: Option<i64>,
    pub now_doing: Option<String>,
    pub eta: Option<i64>,
    pub eta_reason: Option<String>,
    pub title: Option<String>,
    pub detail: Option<String>,
    pub area: Option<String>,
    pub from_who: Option<String>,
    pub link: Option<String>,
    pub source: Option<String>,
    pub updated_at: Option<i64>,
}

/// Apply a change (caller holds the transaction) and log one event per
/// kind of change: item.status, item.eta, item.progress, item.update.
pub fn apply(conn: &Connection, who: &Ident, it: &Item, c: &Change, idem: Option<&str>) -> Res<(Item, String)> {
    let now = now_ms();
    let mut status = it.status.clone();
    if let Some(s) = &c.status {
        if !statuses(&it.kind).contains(&s.as_str()) {
            return Err(format!("{} is not a {} status; use one of {}", s, it.kind, statuses(&it.kind).join(", ")));
        }
        if NEEDS_REASON.contains(&s.as_str()) && c.reason.is_none() && it.reason.is_none() {
            return Err(format!("status {s} needs a reason"));
        }
        status = s.clone();
    }
    let mut progress = c.progress.map(|p| p.clamp(0, 100)).or(it.progress);
    // A task at 100% is done; a task with progress is working.
    if it.kind == "task" && c.status.is_none() {
        if c.progress == Some(100) {
            status = "done".into();
        } else if c.progress.is_some_and(|p| p > 0) && status == "open" {
            status = "working".into();
        }
    }
    if is_done(&it.kind, &status) && it.kind == "task" {
        progress = Some(100);
    }
    let status_changed = status != it.status;
    let owner = c.owner.clone().or(it.owner.clone()).or_else(|| {
        (matches!(status.as_str(), "building" | "working") && status_changed).then(|| who.session.clone()).flatten()
    });
    let started = it.started_at.or_else(|| {
        (progress.unwrap_or(0) > 0 || matches!(status.as_str(), "working" | "building")).then_some(now)
    });
    let done_at = if is_done(&it.kind, &status) { it.done_at.or(Some(c.updated_at.unwrap_or(now))) } else { None };
    let decided_at = if status_changed && matches!(status.as_str(), "approved" | "declined") { Some(now) } else { it.decided_at };
    let eta = c.eta.or(it.eta);
    let last_progress = if c.progress.is_some() && c.progress != it.progress { Some(now) } else { it.last_progress_at };
    let superseded_by = match &c.superseded_by {
        Some(x) => find(conn, x)?.map(|d| d.id).or(Some(x.clone())),
        None => it.superseded_by.clone(),
    };
    conn.execute(
        "UPDATE items SET status = ?, reason = COALESCE(?, reason), owner = ?, release = COALESCE(?, release),
           evidence = COALESCE(?, evidence), decided_by = COALESCE(?, decided_by), superseded_by = ?,
           progress = ?, now_doing = COALESCE(?, now_doing), started_at = ?, eta = ?, done_at = ?,
           last_progress_at = ?, title = COALESCE(?, title), detail = COALESCE(?, detail),
           area = COALESCE(?, area), from_who = COALESCE(?, from_who), link = COALESCE(?, link),
           source = COALESCE(?, source), updated_at = ?,
           status_at = CASE WHEN status = ? THEN status_at ELSE ? END, decided_at = ?
         WHERE id = ?",
        params![
            status, c.reason, owner, c.release, c.evidence, c.decided_by, superseded_by, progress, c.now_doing,
            started, eta, done_at, last_progress, c.title, c.detail, c.area, c.from_who, c.link, c.source,
            c.updated_at.unwrap_or(now), status, c.updated_at.unwrap_or(now), decided_at, it.id
        ],
    )
    .map_err(e)?;
    let nt = find(conn, &it.id)?.ok_or("item vanished")?;
    let subject = format!("i:{}", nt.id);
    let mut parts = Vec::new();
    if status_changed {
        parts.push(format!("{} -> {}", it.status, nt.status));
        append(conn, "item.status", nt.project.as_deref(), Some(&subject), who, None,
            &json!({ "short": nt.short, "from": it.status, "to": nt.status, "reason": c.reason, "release": nt.release, "evidence": c.evidence }))?;
    }
    if c.eta.is_some() && c.eta != it.eta {
        let dir = match (it.eta, nt.eta) {
            (Some(a), Some(b)) if b < a => "earlier",
            (Some(a), Some(b)) if b > a => "later",
            (None, _) => "set",
            _ => "same",
        };
        parts.push(format!("ETA {}", nt.eta.map(|t| eta_text(t, now)).unwrap_or_default()));
        append(conn, "item.eta", nt.project.as_deref(), Some(&subject), who, None,
            &json!({ "short": nt.short, "from": it.eta, "to": nt.eta, "moved": dir, "reason": c.eta_reason }))?;
    }
    if c.progress.is_some() && c.progress != it.progress {
        parts.push(format!("{}%", nt.progress.unwrap_or(0)));
        append(conn, "item.progress", nt.project.as_deref(), Some(&subject), who, None,
            &json!({ "short": nt.short, "from": it.progress, "to": nt.progress, "now_doing": nt.now_doing }))?;
    }
    let other = c.owner.is_some() || c.release.is_some() || c.evidence.is_some() || c.now_doing.is_some() || c.title.is_some() || c.detail.is_some();
    if other {
        append(conn, "item.update", nt.project.as_deref(), Some(&subject), who, None,
            &json!({ "short": nt.short, "owner": c.owner, "release": c.release, "evidence": c.evidence, "now_doing": c.now_doing, "title": c.title }))?;
    }
    if parts.is_empty() {
        parts.push("updated".into());
    }
    let reply = format!("~ {} {}: {}", nt.short, parts.join(", "), clip(&nt.title, 160));
    if let Some(k) = idem {
        append(conn, "item.reply", nt.project.as_deref(), Some(&subject), who, Some(k), &json!({ "reply": reply }))?;
    }
    Ok((nt, reply))
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// A git sha (7 to 40 hex characters, at least one a digit) in the text.
pub fn release_sha(s: &str) -> Option<String> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"(?i)(?-u:\b)[0-9a-f]{7,40}(?-u:\b)").expect("sha"));
    re.find_iter(s).map(|m| m.as_str()).find(|m| m.bytes().any(|b| b.is_ascii_digit())).map(str::to_lowercase)
}

/// A decision goes live only with the release it shipped in.
fn check_live(kind: &str, status: &str, release: Option<&str>) -> Res<()> {
    if kind == "decision" && status == "live" && release.and_then(release_sha).is_none() {
        return Err("live needs a release sha: pass release with the commit it shipped in (7 to 40 hex characters)".into());
    }
    Ok(())
}

/// `links` (a list) and `link` (one), one per line in the link column.
fn links_arg(a: &Value) -> Vec<String> {
    let mut v: Vec<String> = match a.get("links") {
        Some(Value::Array(x)) => x.iter().filter_map(Value::as_str).map(|s| js::trim(s).to_string()).filter(|s| !s.is_empty()).collect(),
        Some(Value::String(s)) if !js::trim(s).is_empty() => vec![js::trim(s).to_string()],
        _ => vec![],
    };
    if let Some(l) = str_arg(a, "link") {
        if !v.contains(&l) {
            v.insert(0, l);
        }
    }
    v
}

/// The owning team: `team`, or `area` as before.
fn team_arg(a: &Value) -> Option<String> {
    str_arg(a, "team").or_else(|| str_arg(a, "area"))
}

fn change_from_args(a: &Value, now: i64) -> Change {
    Change {
        status: str_arg(a, "status"),
        reason: redact(str_arg(a, "reason")),
        owner: str_arg(a, "owner"),
        release: str_arg(a, "release"),
        evidence: redact(str_arg(a, "evidence")),
        decided_by: str_arg(a, "decided_by"),
        superseded_by: str_arg(a, "superseded_by"),
        progress: a.get("progress").and_then(Value::as_i64),
        now_doing: redact(str_arg(a, "now_doing")),
        eta: a.get("eta").and_then(|v| parse_eta(v, now)),
        eta_reason: redact(str_arg(a, "eta_reason")),
        title: redact(str_arg(a, "title")),
        detail: redact(str_arg(a, "detail")),
        area: team_arg(a),
        ..Default::default()
    }
}

fn create_from_args(brain: &Brain, who: &Ident, a: &Value, kind: &str) -> Res<String> {
    // Confirming a capture: its words are the defaults.
    let capture = match (kind, str_arg(a, "from_capture")) {
        ("decision", Some(c)) => {
            let it = find(&brain.store().conn, &c)?.ok_or(format!("no capture {c}"))?;
            if it.kind != "capture" {
                return Err(format!("{c} is not a capture"));
            }
            if it.status != "to_confirm" {
                return Err(format!("{c} is already {}", it.status));
            }
            Some(it)
        }
        (_, Some(_)) => return Err("from_capture works with decision_suggest".into()),
        _ => None,
    };
    let title = redact(str_arg(a, "title").or_else(|| str_arg(a, "what")).or_else(|| capture.as_ref().map(|c| c.title.clone())))
        .ok_or("title is required")?;
    let default_status = match (kind, &capture) {
        ("decision", Some(c)) if c.detail.as_deref() == Some("decline") => "declined",
        ("decision", Some(_)) => "approved",
        ("decision", None) => "suggested",
        _ => "open",
    };
    let status = str_arg(a, "status").unwrap_or_else(|| default_status.into());
    let reason_arg = str_arg(a, "reason").or_else(|| (status == "declined").then(|| capture.as_ref().and_then(|c| c.evidence.clone())).flatten());
    if !statuses(kind).contains(&status.as_str()) {
        return Err(format!("{status} is not a {kind} status; use one of {}", statuses(kind).join(", ")));
    }
    if NEEDS_REASON.contains(&status.as_str()) && reason_arg.is_none() {
        return Err(format!("status {status} needs a reason"));
    }
    check_live(kind, &status, str_arg(a, "release").as_deref())?;
    let replaces = match (kind, str_arg(a, "replaces")) {
        ("decision", Some(r)) => {
            let old = find(&brain.store().conn, &r)?.ok_or(format!("no decision {r} to replace"))?;
            if old.kind != "decision" {
                return Err(format!("{r} is not a decision"));
            }
            Some(old)
        }
        (_, Some(_)) => return Err("replaces works with decisions".into()),
        _ => None,
    };
    let idem = str_arg(a, "idempotency_key");
    if let Some(k) = &idem {
        if let Some(reply) = idem_reply(&brain.store().conn, k)? {
            return Ok(reply);
        }
    }
    let vec = if kind == "decision" { Some(brain.embed_doc_primary(&title)?) } else { None };
    let now = now_ms();
    let mut store = brain.store();
    let project = str_arg(a, "project")
        .or_else(|| capture.as_ref().and_then(|c| c.project.clone()))
        .or_else(|| replaces.as_ref().and_then(|d| d.project.clone()))
        .map(|p| store.resolve_project(&p));
    let similar = match &vec {
        Some(v) => similar_declined(&store.conn, v, DECLINED_SIM)?,
        None => vec![],
    };
    let mut extra = String::new();
    if let Some((d, c)) = similar.first() {
        extra = format!(
            "\nHeads up: this looks like {} \"{}\", declined {}{} (similarity {:.2}).",
            d.short,
            clip(&d.title, 120),
            day(d.status_at),
            d.reason.as_ref().map(|r| format!(": {}", clip(r, 160))).unwrap_or_default(),
            c
        );
    }
    let owner = str_arg(a, "owner").or_else(|| (kind == "task").then(|| who.session.clone()).flatten());
    let links = links_arg(a);
    let n = NewItem {
        kind: kind.into(),
        project,
        area: team_arg(a).or_else(|| replaces.as_ref().and_then(|d| d.area.clone())),
        title,
        detail: redact(str_arg(a, "detail")),
        status,
        reason: redact(reason_arg),
        source: redact(str_arg(a, "source").or_else(|| capture.as_ref().and_then(|c| c.source.clone()))),
        link: (!links.is_empty()).then(|| links.join("\n")),
        from_who: str_arg(a, "from").or_else(|| capture.as_ref().and_then(|c| c.from_who.clone())),
        suggested_by: str_arg(a, "suggested_by").or_else(|| (kind == "decision").then(|| who.label())),
        decided_by: str_arg(a, "decided_by").or_else(|| capture.as_ref().map(|_| "user".to_string())),
        owner,
        release: str_arg(a, "release"),
        evidence: redact(str_arg(a, "evidence").or_else(|| capture.as_ref().and_then(|c| c.evidence.clone()))),
        progress: a.get("progress").and_then(Value::as_i64).map(|p| p.clamp(0, 100)),
        now_doing: redact(str_arg(a, "now_doing")),
        eta: a.get("eta").and_then(|v| parse_eta(v, now)),
        embedding: vec.as_ref().map(|v| crate::embed::to_blob(v)),
        ..Default::default()
    };
    store.tx(|s| {
        let (it, mut reply) = insert(&s.conn, who, &n, idem.as_deref(), &extra)?;
        if let Some(old) = &replaces {
            if old.status != "superseded" {
                let c = Change {
                    status: Some("superseded".into()),
                    reason: Some(format!("replaced by {}", it.short)),
                    superseded_by: Some(it.id.clone()),
                    ..Default::default()
                };
                apply(&s.conn, who, old, &c, None)?;
                reply.push_str(&format!("\nReplaces {} (now superseded).", old.short));
            }
        }
        if let Some(cap) = &capture {
            let c = Change { status: Some("confirmed".into()), superseded_by: Some(it.id.clone()), ..Default::default() };
            apply(&s.conn, who, cap, &c, None)?;
            reply.push_str(&format!("\nConfirms {}.", cap.short));
        }
        Ok(reply)
    })
}

pub fn decision_suggest(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    create_from_args(brain, who, a, "decision")
}

pub fn item_add(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let kind = str_arg(a, "kind").unwrap_or_else(|| "task".into());
    if !KINDS.contains(&kind.as_str()) {
        return Err(format!("kind must be one of {}", KINDS.join(", ")));
    }
    create_from_args(brain, who, a, &kind)
}

pub fn item_update(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let id = str_arg(a, "id").ok_or("id is required (for example D12, A3 or T7)")?;
    let idem = str_arg(a, "idempotency_key");
    let mut store = brain.store();
    if let Some(k) = &idem {
        if let Some(reply) = idem_reply(&store.conn, k)? {
            return Ok(reply);
        }
    }
    let mut c = change_from_args(a, now_ms());
    let links = links_arg(a);
    store.tx(|s| {
        let it = find(&s.conn, &id)?.ok_or(format!("no item {id}"))?;
        if let Some(st) = &c.status {
            check_live(&it.kind, st, c.release.as_deref().or(it.release.as_deref()))?;
        }
        if !links.is_empty() {
            let mut all: Vec<String> = it.link.as_deref().unwrap_or("").lines().map(str::to_string).filter(|l| !l.is_empty()).collect();
            for l in links {
                if !all.contains(&l) {
                    all.push(l);
                }
            }
            c.link = Some(all.join("\n"));
        }
        apply(&s.conn, who, &it, &c, idem.as_deref()).map(|(_, r)| r)
    })
}

pub fn decision_set_status(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    if str_arg(a, "status").is_none() {
        return Err("status is required".into());
    }
    item_update(brain, who, a)
}

fn status_filter<'a>(kind: Option<&str>, f: Option<&'a str>) -> Vec<&'a str> {
    let open: Vec<&str> = match kind {
        Some("decision") => DECISION_OPEN.to_vec(),
        Some("ask") => vec!["open"],
        Some("task") => vec!["open", "working", "needs", "blocked"],
        Some("capture") => vec!["to_confirm"],
        _ => vec!["approved", "waiting", "building", "in_release", "live", "open", "working", "needs", "blocked"],
    };
    match f.unwrap_or("open") {
        "open" => open,
        "waiting" => vec!["waiting"],
        "all" => vec![],
        s => vec![s],
    }
}

pub fn render_list(rows: &[Item], empty: &str) -> String {
    if rows.is_empty() {
        return empty.into();
    }
    let now = now_ms();
    rows.iter()
        .map(|d| {
            let mut l = line(d, now);
            if let Some(r) = &d.reason {
                if NEEDS_REASON.contains(&d.status.as_str()) {
                    l.push_str(&format!(": {}", clip(r, 160)));
                }
            }
            l
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn item_list(brain: &Brain, _who: &Ident, a: &Value, forced_kind: Option<&str>) -> Res<String> {
    let kind = forced_kind.map(str::to_string).or_else(|| str_arg(a, "kind"));
    let filter = str_arg(a, "status");
    let statuses = status_filter(kind.as_deref(), filter.as_deref());
    let limit = a.get("limit").and_then(Value::as_i64).unwrap_or(30).clamp(1, 200);
    let offset = str_arg(a, "cursor").and_then(|c| c.parse().ok()).unwrap_or(0);
    let project = str_arg(a, "project");
    let owner = str_arg(a, "owner");
    let area = str_arg(a, "area");
    let rows = list(
        &mut brain.reader(),
        &Filter { kind: kind.as_deref(), project: project.as_deref(), statuses, owner: owner.as_deref(), area: area.as_deref(), areas: Vec::new(), limit, offset },
    )?;
    if wants_json(a) {
        let next = (rows.len() as i64 == limit).then(|| (offset + limit).to_string());
        return Ok(json!({ "items": rows, "next_cursor": next }).to_string());
    }
    Ok(render_list(&rows, &format!("No {} {}.", filter.as_deref().unwrap_or("open"), kind.as_deref().map(|k| format!("{k}s")).unwrap_or_else(|| "items".into()))))
}

/// Decisions without an embedding (rows the tracker importer wrote) get one,
/// up to `n` at a time, so similar-idea warnings and capture checks see them.
pub fn embed_missing(brain: &Brain, n: i64) -> usize {
    let rows: Vec<(String, String)> = {
        let r = brain.reader();
        let Ok(mut st) = r.conn.prepare("SELECT id, title FROM items WHERE kind = 'decision' AND embedding IS NULL ORDER BY num LIMIT ?") else { return 0 };
        st.query_map([n], |r| Ok((r.get(0)?, r.get(1)?))).map(|it| it.filter_map(Result::ok).collect()).unwrap_or_default()
    };
    let mut done = 0;
    for (id, title) in rows {
        let Ok(v) = brain.embed_doc_primary(&title) else { break };
        let _jobs = crate::ledger::JOBS.lock().unwrap_or_else(|p| p.into_inner());
        if brain
            .store()
            .conn
            .execute("UPDATE items SET embedding = ? WHERE id = ? AND embedding IS NULL", params![crate::embed::to_blob(&v), id])
            .is_ok()
        {
            done += 1;
        }
    }
    done
}

// ---------------------------------------------------------------------------
// Self-audit
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, serde::Serialize)]
pub struct Flag {
    pub item: String,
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
    let ask_h = meta_num(&store.conn, "audit_ask_hours", 24);
    let progress_h = meta_num(&store.conn, "audit_progress_hours", 4);
    let rows = list(
        store,
        &Filter {
            kind: None,
            project,
            statuses: vec!["suggested", "approved", "waiting", "building", "in_release", "open", "working", "needs", "blocked"],
            owner: None,
            area: None,
            areas: Vec::new(),
            limit: 500,
            offset: 0,
        },
    )?;
    let mut flags = Vec::new();
    for d in &rows {
        let t = clip(&d.title, 140);
        let mut push = |flag: &'static str, line: String| flags.push(Flag { item: d.short.clone(), flag, line });
        if let Some(eta) = d.eta {
            if eta < now {
                push("late", format!("- {} {} past its ETA, still {}: {t}", d.short, age(eta, now), d.status));
            }
        }
        match (d.kind.as_str(), d.status.as_str()) {
            ("decision", "suggested") if now - d.created_at > waiting_h * h => {
                push("waiting", format!("- {} waiting on a decision for {}: {t}", d.short, age(d.created_at, now)))
            }
            ("decision", "approved" | "building" | "in_release") => {
                let since = d.decided_at.unwrap_or(d.created_at);
                if now - since > approved_h * h {
                    push("not_live", format!("- {} approved {} ago, still {}, not live: {t}", d.short, age(since, now), d.status));
                } else if d.status == "building" && now - d.status_at > building_h * h {
                    push("stuck", format!("- {} stuck in building for {}: {t}", d.short, age(d.status_at, now)));
                }
                if d.owner.is_none() && now - d.status_at > owner_h * h {
                    push("no_owner", format!("- {} has no owner ({} {}): {t}", d.short, d.status, age(d.status_at, now)));
                }
            }
            ("decision", "waiting") => {
                if d.owner.is_none() && now - d.status_at > owner_h * h {
                    push("no_owner", format!("- {} has no owner (waiting {}): {t}", d.short, age(d.status_at, now)));
                }
            }
            ("ask", "open") => {
                if now - d.created_at > ask_h * h {
                    push("ask_open", format!("- {} ask open for {}{}: {t}", d.short, age(d.created_at, now), d.from_who.as_ref().map(|f| format!(" (from {f})")).unwrap_or_default()));
                }
                if d.owner.is_none() && now - d.created_at > owner_h * h {
                    push("no_owner", format!("- {} ask has no owner: {t}", d.short));
                }
            }
            _ => {}
        }
        let working = matches!(d.status.as_str(), "working" | "building");
        let last = d.last_progress_at.unwrap_or(d.status_at);
        if working && now - last > progress_h * h {
            push("no_progress", format!("- {} no progress for {} ({}%): {t}", d.short, age(last, now), d.progress.unwrap_or(0)));
        }
    }
    Ok(flags)
}

// ---------------------------------------------------------------------------
// The tracker part of memory_resume
// ---------------------------------------------------------------------------

/// Sections in priority order, each a heading and its lines.
pub fn resume_sections(store: &mut Store, project: Option<&str>) -> Res<Vec<(String, Vec<String>)>> {
    let now = now_ms();
    let flags = audit(store, project)?;
    let tasks = list_kind(store, "task", project, &["working", "needs", "blocked", "open"], 8)?;
    let open = list_kind(store, "decision", project, &DECISION_OPEN, 12)?;
    let asks = list_kind(store, "ask", project, &["open"], 8)?;
    let waiting = list_kind(store, "decision", project, &["suggested"], 6)?;
    let declined = list_kind(store, "decision", project, &["declined"], 8)?;
    let captures = list_kind(store, "capture", project, &["to_confirm"], 6)?;
    Ok(vec![
        ("Needs attention (self-audit):".into(), flags.iter().map(|f| f.line.clone()).collect()),
        (
            "To confirm (picked up from conversations; confirm with decision_suggest from_capture, or item_update status dismissed):".into(),
            captures.iter().map(capture_line).collect(),
        ),
        ("In progress:".into(), tasks.iter().map(|d| line(d, now)).collect()),
        ("Open approvals (not verified yet):".into(), open.iter().map(|d| line(d, now)).collect()),
        ("Open asks:".into(), asks.iter().map(|d| line(d, now)).collect()),
        ("Waiting on a decision:".into(), waiting.iter().map(|d| line(d, now)).collect()),
        (
            "Declined, do not propose again:".into(),
            declined
                .iter()
                .map(|d| {
                    format!(
                        "- {} {}{} ({})",
                        d.short,
                        clip(&d.title, 120),
                        d.reason.as_ref().map(|r| format!(": {}", clip(r, 120))).unwrap_or_default(),
                        day(d.status_at)
                    )
                })
                .collect(),
        ),
    ])
}

/// One capture: what was said, by whom and when.
pub fn capture_line(c: &Item) -> String {
    format!(
        "- {} ({}{}) \"{}\": {}{}",
        c.short,
        c.detail.as_deref().unwrap_or("capture"),
        match c.detail.as_deref() {
            Some("voice-record") => ", low confidence".to_string(),
            _ => c.from_who.as_deref().filter(|f| *f != "user").map(|f| format!(" from {f}")).unwrap_or_default(),
        },
        clip(c.evidence.as_deref().unwrap_or(""), 80),
        clip(&c.title, 140),
        c.link.as_deref().map(|l| format!(" (may replace {l})")).unwrap_or_default()
    )
}

pub fn pack_sections(sections: Vec<(String, Vec<String>)>, budget: i64) -> (Vec<String>, i64) {
    let mut out: Vec<String> = Vec::new();
    let mut used = 0i64;
    for (head, lines) in sections {
        if lines.is_empty() {
            continue;
        }
        let mut cost = estimate_tokens(&head) as i64;
        let mut taken = Vec::new();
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
    (out, used)
}

/// "D12 is live ..." in a save moves that item to live with the text as evidence.
pub fn auto_live(store: &mut Store, who: &Ident, text: &str) -> Res<Option<String>> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(?-u:\b)D(\d{1,6})(?-u:\b)[^.\n]{0,40}?(?-u:\b)(?:is|are|went|now|has gone)\s+live(?-u:\b)").expect("auto live")
    });
    let Some(c) = re.captures(text) else { return Ok(None) };
    let Some(d) = find(&store.conn, &format!("D{}", &c[1]))? else { return Ok(None) };
    if d.kind != "decision" || !matches!(d.status.as_str(), "approved" | "building" | "in_release") {
        return Ok(None);
    }
    // Live needs the release sha: from the save, or already on the item.
    let Some(release) = release_sha(text).or_else(|| d.release.as_deref().and_then(release_sha)) else { return Ok(None) };
    let change = Change { status: Some("live".into()), release: Some(release), evidence: Some(clip(text, 400)), ..Default::default() };
    store.tx(|s| {
        let (nd, _) = apply(&s.conn, who, &d, &change, None)?;
        Ok(Some(format!("~ {} {} -> live (from this save)", nd.short, d.status)))
    })
}

// ---------------------------------------------------------------------------
// Importers (idempotent by external id)
// ---------------------------------------------------------------------------

#[derive(Default, Debug, serde::Serialize)]
pub struct ImportReport {
    pub rows: usize,
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub skipped: usize,
}

/// "2026-11-24 03:50" or "2026-12-27 16:30 PKT" (local time) to epoch ms.
fn tracker_time(s: &str) -> Option<i64> {
    let t = s.trim().trim_end_matches(" PKT");
    if t.len() < 10 {
        return None;
    }
    let iso = if t.len() >= 16 { format!("{}T{}+05:00", &t[..10], &t[11..16]) } else { format!("{}T00:00+05:00", &t[..10]) };
    parse_eta(&json!(iso), 0)
}

/// Map one tracker status onto the lifecycle: (status, release, superseded_by, reason).
fn map_tracker_status(kind: &str, raw: &str) -> (String, Option<String>, Option<String>, Option<String>) {
    let s = js::trim(raw);
    let l = s.to_lowercase();
    if kind == "ask" {
        let st = match l.as_str() {
            "answered" => "answered",
            "done" | "closed" | "verified" | "live" => "done",
            "stale" => "stale",
            _ => "open",
        };
        return (st.into(), None, None, None);
    }
    if let Some(rest) = l.strip_prefix("superseded") {
        let by = s[s.len() - rest.len()..].trim_start_matches([' ', ':']).trim_start_matches("by").trim();
        let first = by.split([',', ' ']).find(|x| !x.is_empty()).map(str::to_string);
        return ("superseded".into(), None, first, Some(if by.is_empty() { "superseded".into() } else { format!("superseded by {by}") }));
    }
    if let Some(rest) = l.strip_prefix("parked") {
        let reason = s[s.len() - rest.len()..].trim_start_matches([':', ' ']).to_string();
        return ("parked".into(), None, None, Some(if reason.is_empty() { "parked".into() } else { reason }));
    }
    if let Some(rest) = l.strip_prefix("in release") {
        let rel = s[s.len() - rest.len()..].trim().to_string();
        return ("in_release".into(), (!rel.is_empty()).then_some(rel), None, None);
    }
    let st = if l.starts_with("live") {
        "live"
    } else {
        match l.as_str() {
            "verified" | "done" => "verified",
            "waiting" | "suggested" => "suggested",
            "building" => "building",
            "declined" => "declined",
            "open" | "approved" => "approved",
            _ => "approved",
        }
    };
    (st.into(), None, None, None)
}

/// Import an approval tracker (JSONL: id, approved, what, source, area,
/// owner, status, release, evidence, updated, note, kind, from, channel,
/// assigned_to_<user>, last). Re-running updates rows by id, never
/// duplicates. Rows assigned to the user get `user` as their owner.
pub fn import_tracker(brain: &Brain, path: &std::path::Path, project: &str, user: &str) -> Res<ImportReport> {
    let raw = std::fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let who = Ident { agent: Some("thinktank-import".into()), app: Some(format!("import {}", path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default())), ..Default::default() };
    let mut rep = ImportReport::default();
    let mut store = brain.store();
    let project = store.resolve_project(project);
    // Two passes: rows first, then superseded_by links to other rows.
    let mut links: Vec<(String, String)> = Vec::new();
    store.tx(|s| {
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(d) = serde_json::from_str::<Value>(line) else {
                rep.skipped += 1;
                continue;
            };
            let Some(rid) = d["id"].as_str().map(str::to_string) else {
                rep.skipped += 1;
                continue;
            };
            rep.rows += 1;
            let kind = if d["kind"].as_str() == Some("ask") || d["area"].as_str() == Some("ask") { "ask" } else { "decision" };
            let ext = format!("tracker:{rid}");
            let txt = |k: &str| d[k].as_str().map(|v| crate::redact::redact_secrets(js::trim(v)).text).filter(|v| !v.is_empty());
            let what = txt("what").unwrap_or_else(|| rid.clone());
            let (status, release_from_status, sup, reason) = map_tracker_status(kind, d["status"].as_str().unwrap_or(""));
            let assigned = d.as_object().is_some_and(|o| o.iter().any(|(k, v)| k.starts_with("assigned_to_") && *v == json!(true)));
            let owner = if assigned { Some(user.to_string()) } else { txt("owner") };
            let title = format!("{rid}: {}", clip(&what, 200));
            let detail = {
                let mut parts = vec![what.clone()];
                if let Some(n) = txt("note") {
                    parts.push(format!("Note: {n}"));
                }
                if let Some(c) = txt("channel") {
                    parts.push(format!("Channel: {c}"));
                }
                if let Some(l) = txt("last") {
                    parts.push(format!("Last: {l}"));
                }
                Some(parts.join("\n"))
            };
            let updated = d["updated"].as_str().and_then(tracker_time);
            let approved = d["approved"].as_str().and_then(tracker_time);
            let release = txt("release").or(release_from_status);
            if let Some(sb) = &sup {
                links.push((ext.clone(), format!("tracker:{sb}")));
            }
            match find(&s.conn, &ext)? {
                None => {
                    let n = NewItem {
                        kind: kind.into(),
                        project: Some(project.clone()),
                        area: txt("area").filter(|a| a != "ask"),
                        title,
                        detail,
                        status,
                        reason,
                        source: txt("source"),
                        link: None,
                        from_who: txt("from"),
                        decided_by: (kind == "decision").then(|| user.to_string()),
                        owner,
                        release,
                        evidence: txt("evidence"),
                        ext_id: Some(ext),
                        created_at: approved.or(updated),
                        decided_at: approved,
                        updated_at: updated,
                        ..Default::default()
                    };
                    insert(&s.conn, &who, &n, None, "")?;
                    rep.created += 1;
                }
                Some(it) => {
                    let differs = |a: &Option<String>, b: &Option<String>| b.is_some() && a != b;
                    let c = Change {
                        status: (it.status != status).then(|| status.clone()),
                        reason: if differs(&it.reason, &reason) { reason } else { None },
                        owner: if differs(&it.owner, &owner) { owner } else { None },
                        release: if differs(&it.release, &release) { release } else { None },
                        evidence: if differs(&it.evidence, &txt("evidence")) { txt("evidence") } else { None },
                        title: (it.title != title).then_some(title),
                        detail: if differs(&it.detail, &detail) { detail } else { None },
                        updated_at: updated,
                        ..Default::default()
                    };
                    let changed = c.status.is_some() || c.reason.is_some() || c.owner.is_some() || c.release.is_some()
                        || c.evidence.is_some() || c.title.is_some() || c.detail.is_some();
                    if changed {
                        apply(&s.conn, &who, &it, &c, None)?;
                        rep.updated += 1;
                    } else {
                        rep.unchanged += 1;
                    }
                }
            }
        }
        for (from, to) in &links {
            if let (Some(a), Some(b)) = (find(&s.conn, from)?, find(&s.conn, to)?) {
                if a.superseded_by.as_deref() != Some(b.id.as_str()) {
                    s.conn
                        .execute("UPDATE items SET superseded_by = ? WHERE id = ?", params![b.id, a.id])
                        .map_err(e)?;
                }
            }
        }
        Ok(())
    })?;
    Ok(rep)
}

/// Import v1 memories written as "ASK <source> | from | what | owner | status".
pub fn import_v1_asks(brain: &Brain) -> Res<ImportReport> {
    let rows: Vec<(i64, String, Option<String>, i64)> = {
        let s = brain.store();
        let mut st = s
            .conn
            .prepare("SELECT id, text, project, ts FROM memories WHERE status = 'active' AND text GLOB 'ASK *'")
            .map_err(e)?;
        let r = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        r
    };
    let who = Ident { agent: Some("thinktank-import".into()), app: Some("import v1 asks".into()), ..Default::default() };
    let mut rep = ImportReport::default();
    let mut store = brain.store();
    store.tx(|s| {
        for (mid, text, project, ts) in &rows {
            let parts: Vec<&str> = text[4..].split('|').map(str::trim).collect();
            if parts.len() < 3 {
                rep.skipped += 1;
                continue;
            }
            rep.rows += 1;
            let (source, from, what) = (parts[0], parts[1], parts[2]);
            let owner = parts.get(3).filter(|o| !o.is_empty()).map(|o| o.to_string());
            let (status, ..) = map_tracker_status("ask", parts.get(4).copied().unwrap_or("open"));
            let ext = format!("v1-ask:{mid}");
            match find(&s.conn, &ext)? {
                Some(it) => {
                    if it.status != status {
                        apply(&s.conn, &who, &it, &Change { status: Some(status), ..Default::default() }, None)?;
                        rep.updated += 1;
                    } else {
                        rep.unchanged += 1;
                    }
                }
                None => {
                    let n = NewItem {
                        kind: "ask".into(),
                        project: project.clone(),
                        title: clip(what, 200),
                        detail: Some(what.to_string()),
                        status,
                        source: Some(source.to_string()),
                        from_who: (!from.is_empty()).then(|| from.to_string()),
                        owner,
                        ext_id: Some(ext),
                        created_at: Some(*ts),
                        ..Default::default()
                    };
                    insert(&s.conn, &who, &n, None, "")?;
                    rep.created += 1;
                }
            }
        }
        Ok(())
    })?;
    Ok(rep)
}

/// The session's current task (for brain_post status with progress/ETA).
pub fn session_task(conn: &Connection, session: &str) -> Res<Option<Item>> {
    conn.query_row(
        &format!("SELECT {ITEM_COLS} FROM items WHERE kind = 'task' AND owner = ? AND status IN ('working','needs','blocked','open') ORDER BY updated_at DESC LIMIT 1"),
        [session],
        row_to_item,
    )
    .optional()
    .map_err(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_status_mapping() {
        assert_eq!(map_tracker_status("decision", "superseded by L160, L266").0, "superseded");
        assert_eq!(map_tracker_status("decision", "superseded by L160, L266").2.as_deref(), Some("L160"));
        assert_eq!(map_tracker_status("decision", "in release chat 2.7.2").1.as_deref(), Some("chat 2.7.2"));
        assert_eq!(map_tracker_status("decision", "live (standing rule)").0, "live");
        assert_eq!(map_tracker_status("decision", "done").0, "verified");
        assert_eq!(map_tracker_status("decision", "waiting").0, "suggested");
        let p = map_tracker_status("decision", "parked: owner's call: later");
        assert_eq!((p.0.as_str(), p.3.as_deref()), ("parked", Some("owner's call: later")));
        assert_eq!(map_tracker_status("ask", "answered").0, "answered");
        assert_eq!(map_tracker_status("ask", "whatever").0, "open");
    }

    #[test]
    fn eta_parsing() {
        let now = 1_798_365_600_000; // 2026-12-27T10:00Z
        assert_eq!(parse_eta(&json!("90m"), now), Some(now + 90 * 60_000));
        assert_eq!(parse_eta(&json!("2h"), now), Some(now + 7_200_000));
        assert_eq!(parse_eta(&json!(45), now), Some(now + 45 * 60_000));
        assert_eq!(parse_eta(&json!("2026-12-27T12:00Z"), now), Some(now + 7_200_000));
        assert_eq!(parse_eta(&json!("2026-12-27T17:00+05:00"), now), Some(now + 7_200_000));
        assert_eq!(tracker_time("2026-12-27 15:00 PKT"), Some(now));
    }
}
