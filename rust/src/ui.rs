//! The read-only UI API for the thinktank app (contract agreed with the app
//! session, see rust/UI-API.md). A connection that says hello with
//! `"role": "ui"` may only call `ui.*` and `status`: there is no write route
//! at all. The daemon does the counting, sorting and paging, and pushes
//! changes on one subscribed stream, coalesced, so the app only draws.

use crate::format::clip;
use crate::items::{self, Item, ITEM_COLS};
use crate::js::now_ms;
use crate::ledger::{meta_num, short_session};
use crate::store::{Res, Store};
use crate::tools::Brain;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

/// Ops a UI connection may use. Everything else is refused.
pub fn allowed(op: &str) -> bool {
    op == "status" || (op.starts_with("ui.") && OPS.contains(&op))
}

pub const OPS: [&str; 13] = [
    "ui.summary", "ui.projects", "ui.room", "ui.tasks", "ui.timeline", "ui.approvals", "ui.decision", "ui.accounts",
    "ui.search", "ui.subscribe", "ui.captures", "ui.done", "ui.report",
];

const MAX_REPLY: usize = 256 * 1024;

fn start_of_day(now: i64) -> i64 {
    // Local midnight.
    let off = local_offset(now);
    let local = now + off;
    local - local.rem_euclid(86_400_000) - off
}

fn local_offset(at: i64) -> i64 {
    #[cfg(unix)]
    {
        let t: libc::time_t = (at / 1000) as libc::time_t;
        // SAFETY: localtime_r writes only into the struct we pass.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { !libc::localtime_r(&t, &mut tm).is_null() } {
            return tm.tm_gmtoff as i64 * 1000;
        }
        0
    }
    #[cfg(not(unix))]
    {
        let _ = at;
        0
    }
}

struct Session {
    session: String,
    parent: Option<String>,
    agent: Option<String>,
    app: Option<String>,
    project: Option<String>,
    task: Option<String>,
    state: Option<String>,
    started_at: i64,
    last_seen: i64,
}

fn live_sessions(store: &Store, now: i64) -> Res<Vec<Session>> {
    let mut st = store
        .conn
        .prepare_cached(
            "SELECT session, parent, agent, app, project, task, state, started_at, last_seen
             FROM now_sessions WHERE expires_at > ? ORDER BY last_seen DESC LIMIT 2000",
        )
        .map_err(e)?;
    let rows = st
        .query_map([now], |r| {
            Ok(Session {
                session: r.get(0)?,
                parent: r.get(1)?,
                agent: r.get(2)?,
                app: r.get(3)?,
                project: r.get(4)?,
                task: r.get(5)?,
                state: r.get(6)?,
                started_at: r.get(7)?,
                last_seen: r.get(8)?,
            })
        })
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows)
}

fn open_tasks(store: &Store) -> Res<Vec<Item>> {
    let mut st = store
        .conn
        .prepare_cached(&format!(
            "SELECT {ITEM_COLS} FROM items WHERE kind = 'task' AND status IN ('open','working','needs','blocked') ORDER BY updated_at DESC LIMIT 5000"
        ))
        .map_err(e)?;
    let rows = st.query_map([], items::row_to_item).map_err(e)?.collect::<Result<Vec<_>, _>>().map_err(e)?;
    Ok(rows)
}

/// Previous ETA and its reason, from the last item.eta event.
fn eta_prev(store: &Store, item_id: &str) -> (Option<i64>, Option<String>) {
    store
        .conn
        .query_row(
            "SELECT payload FROM events WHERE subject = ? AND type = 'item.eta' ORDER BY seq DESC LIMIT 1",
            [format!("i:{item_id}")],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|p| serde_json::from_str::<Value>(&p).ok())
        .map(|v| (v["from"].as_i64(), v["reason"].as_str().map(str::to_string)))
        .unwrap_or((None, None))
}

/// A session's latest step, from the step hook (kept in memory only).
#[derive(Clone, Debug, Default)]
pub struct Step {
    pub step: String,
    pub tool: String,
    pub ms: i64,
    pub project: Option<String>,
    /// When presence was last written for it.
    pub touched: i64,
    /// The step time last pushed, and when.
    pub pushed_ms: i64,
    pub pushed_at: i64,
}

/// A step this recent means the session is working.
const STEP_WORKING_MS: i64 = 120_000;

struct Ctx {
    now: i64,
    stalled_ms: i64,
    progress_ms: i64,
    sessions: Vec<Session>,
    tasks: Vec<Item>,
    steps: HashMap<String, Step>,
}

impl Ctx {
    fn load(store: &Store) -> Res<Self> {
        Self::load_with(store, HashMap::new())
    }

    fn load_with(store: &Store, steps: HashMap<String, Step>) -> Res<Self> {
        let now = now_ms();
        Ok(Ctx {
            now,
            stalled_ms: meta_num(&store.conn, "ui_stalled_secs", 300) * 1000,
            progress_ms: meta_num(&store.conn, "audit_progress_hours", 4) * 3_600_000,
            sessions: live_sessions(store, now)?,
            tasks: open_tasks(store)?,
            steps,
        })
    }

    fn task_of(&self, session: &str) -> Option<&Item> {
        self.tasks.iter().find(|t| t.owner.as_deref() == Some(session))
    }

    fn stalled_task(&self, t: &Item) -> bool {
        t.status == "working" && self.now - t.last_progress_at.unwrap_or(t.status_at) > self.progress_ms
    }

    fn agent(&self, store: &Store, s: &Session) -> Value {
        let task = self.task_of(&s.session);
        let step = self.steps.get(&s.session);
        let stepping = step.is_some_and(|x| self.now - x.ms < STEP_WORKING_MS);
        let stalled = self.now - s.last_seen.max(step.map(|x| x.ms).unwrap_or(0)) > self.stalled_ms;
        let st = s.state.as_deref();
        let state = if st == Some("needs") || task.is_some_and(|t| t.status == "needs") {
            "needs"
        } else if st == Some("blocked") || task.is_some_and(|t| t.status == "blocked" || self.stalled_task(t)) {
            "stuck"
        } else if stepping
            || (!stalled && (task.is_some_and(|t| t.status == "working") || st == Some("working") || self.now - s.last_seen < 120_000))
        {
            "working"
        } else {
            "idle"
        };
        let kind = if s.agent.as_deref() == Some("claude-desktop") {
            "app"
        } else if s.parent.is_some() {
            "sub-agent"
        } else {
            "session"
        };
        let helpers = self.sessions.iter().filter(|o| o.parent.as_deref() == Some(s.session.as_str())).count();
        let from_project = s
            .parent
            .as_ref()
            .and_then(|p| self.sessions.iter().find(|o| &o.session == p))
            .and_then(|p| p.project.clone())
            .filter(|p| Some(p) != s.project.as_ref());
        let (eta_prev, eta_reason) = task.map(|t| eta_prev(store, &t.id)).unwrap_or((None, None));
        json!({
            "session": s.session,
            "parent": s.parent,
            "name": format!("{} {}", s.agent.as_deref().unwrap_or("agent"), short_session(&s.session)),
            "app": s.app,
            "project": s.project,
            "kind": kind,
            "state": state,
            "progress": task.and_then(|t| t.progress),
            "task": task.map(|t| clip(&t.title, 60)).or(s.task.as_ref().map(|t| clip(t, 60))),
            "started_ms": task.and_then(|t| t.started_at).unwrap_or(s.started_at),
            "eta_ms": task.and_then(|t| t.eta),
            "eta_prev_ms": eta_prev,
            "eta_reason": eta_reason,
            "heartbeat_ms": s.last_seen,
            "stalled": stalled,
            "helpers": helpers,
            "from_project": from_project,
            "step": step.map(|x| x.step.clone()),
            "step_ms": step.map(|x| x.ms),
            "tool": step.map(|x| x.tool.clone()),
        })
    }

    fn task_json(&self, store: &Store, t: &Item) -> Value {
        let (prev, reason) = eta_prev(store, &t.id);
        json!({
            "id": t.short,
            "title": clip(&t.title, 40),
            "project": t.project,
            "owner": { "session": t.owner, "name": t.owner.as_deref().map(|o| if o.starts_with("local_") { short_session(o) } else { clip(o, 30) }) },
            "progress": t.progress,
            "started_ms": t.started_at,
            "eta_ms": t.eta,
            "eta_prev_ms": prev,
            "eta_reason": reason,
            "last_progress_ms": t.last_progress_at,
            "late": t.eta.is_some_and(|x| x < self.now),
            "stalled": self.stalled_task(t),
            "status": t.status,
        })
    }

    /// Late first, then stalled, then soonest ETA, then most recent.
    fn ordered_tasks(&self, project: Option<&str>) -> Vec<&Item> {
        let mut v: Vec<&Item> = self
            .tasks
            .iter()
            .filter(|t| project.is_none_or(|p| t.project.as_deref() == Some(p)))
            .collect();
        let now = self.now;
        v.sort_by_key(|t| {
            let late = t.eta.is_some_and(|x| x < now);
            (!late, !self.stalled_task(t), t.eta.unwrap_or(i64::MAX), -t.updated_at)
        });
        v
    }
}

/// Which decision replaces which, by short id (D12), for DecisionMini.
#[derive(Default)]
struct Rel {
    short: HashMap<String, String>,
    replaces: HashMap<String, Vec<String>>,
}

impl Rel {
    fn load(conn: &rusqlite::Connection) -> Rel {
        let mut rel = Rel::default();
        let Ok(mut st) = conn.prepare_cached("SELECT id, kind, num, superseded_by FROM items WHERE kind IN ('decision', 'capture')") else { return rel };
        let rows: Vec<(String, String, i64, Option<String>)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map(|it| it.filter_map(Result::ok).collect())
            .unwrap_or_default();
        for (id, kind, num, _) in &rows {
            rel.short.insert(id.clone(), format!("{}{num}", if kind == "capture" { 'C' } else { 'D' }));
        }
        for (id, kind, _, sb) in &rows {
            if let (Some(sb), true) = (sb, kind == "decision") {
                let me = rel.short.get(id).cloned().unwrap_or_default();
                rel.replaces.entry(sb.clone()).or_default().push(me);
            }
        }
        rel
    }

    fn short_of(&self, id: &str) -> String {
        self.short.get(id).cloned().unwrap_or_else(|| id.to_string())
    }
}

fn decision_mini(d: &Item, flags: &HashMap<String, Vec<&'static str>>, now: i64, rel: &Rel) -> Value {
    json!({
        "id": d.short,
        "short": clip(&d.title, 40),
        "title": clip(&d.title, 80),
        "status": d.status,
        "owner": d.owner,
        "release": d.release,
        "project": d.project,
        "area": d.area,
        "age_h": (now - d.status_at) / 3_600_000,
        "status_ms": d.status_at,
        "flags": flags.get(&d.short).cloned().unwrap_or_default(),
        "progress": d.progress,
        "eta_ms": d.eta,
        "links": d.link.as_deref().map(|l| l.lines().filter(|x| !x.is_empty()).map(link_json).collect::<Vec<_>>()).unwrap_or_default(),
        "reason": d.reason.as_deref().map(|r| clip(r, 60)),
        "sha": d.release.as_deref().and_then(items::release_sha),
        "replaces": rel.replaces.get(&d.id).cloned().unwrap_or_default(),
        "replaced_by": d.superseded_by.as_deref().map(|x| rel.short_of(x)),
    })
}

/// One link: `{kind (mockup, file, url or commit), href, label}`.
fn link_json(href: &str) -> Value {
    let h = href.trim();
    let lower = h.to_lowercase();
    let is_sha = h.len() >= 7 && h.len() <= 40 && h.bytes().all(|b| b.is_ascii_hexdigit()) && h.bytes().any(|b| b.is_ascii_digit());
    let image = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".fig"].iter().any(|x| lower.split(['?', '#']).next().unwrap_or("").ends_with(x));
    let kind = if is_sha {
        "commit"
    } else if lower.contains("mockup") || image {
        "mockup"
    } else if lower.starts_with("http://") || lower.starts_with("https://") {
        "url"
    } else {
        "file"
    };
    let label = if is_sha {
        h.chars().take(7).collect::<String>()
    } else {
        h.split(['?', '#']).next().unwrap_or(h).trim_end_matches('/').rsplit('/').next().unwrap_or(h).to_string()
    };
    json!({ "kind": kind, "href": h, "label": label })
}

/// A capture for the UI.
fn capture_json(c: &Item) -> Value {
    json!({
        "id": c.short,
        "statement": c.title,
        "quote": c.evidence,
        "guess": c.detail,
        "confidence": crate::capture::confidence(c.detail.as_deref().unwrap_or("")),
        "status": c.status,
        "project": c.project,
        "session": c.session,
        "from": c.from_who,
        "at_ms": c.created_at,
        "may_replace": c.link,
        "confirmed_as": c.superseded_by,
    })
}

fn flag_name(f: &str) -> &'static str {
    match f {
        "not_live" => "notlive",
        "stuck" | "no_progress" => "stuck",
        "no_owner" => "noowner",
        "waiting" => "waiting",
        "late" => "late",
        "ask_open" => "askopen",
        _ => "other",
    }
}

fn done_today(store: &Store, since: i64, project: Option<&str>) -> Res<i64> {
    store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM items WHERE done_at >= ?1 AND (?2 IS NULL OR project = ?2)",
            params![since, project],
            |r| r.get(0),
        )
        .map_err(e)
}

fn planned_today(store: &Store, since: i64, project: Option<&str>) -> Res<i64> {
    store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM items WHERE eta >= ?1 AND eta < ?1 + 86400000 AND done_at IS NULL AND (?2 IS NULL OR project = ?2)",
            params![since, project],
            |r| r.get(0),
        )
        .map_err(e)
}

fn str_arg<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn limit_arg(a: &Value, default: i64) -> i64 {
    a.get("limit").and_then(Value::as_i64).unwrap_or(default).clamp(1, 200)
}

fn cursor_arg(a: &Value) -> usize {
    a.get("cursor").and_then(Value::as_str).and_then(|c| c.parse().ok()).unwrap_or(0)
}

pub fn summary(brain: &Brain) -> Res<Value> {
    let store = brain.reader();
    let ctx = Ctx::load_with(&store, steps_of(brain))?;
    let agents: Vec<Value> = ctx.sessions.iter().map(|s| ctx.agent(&store, s)).collect();
    let count = |st: &str| agents.iter().filter(|a| a["state"] == st).count();
    let mut projects: HashMap<String, usize> = HashMap::new();
    for s in &ctx.sessions {
        *projects.entry(s.project.clone().unwrap_or_else(|| "(none)".into())).or_default() += 1;
    }
    let mut projects: Vec<(String, usize)> = projects.into_iter().collect();
    projects.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let since = start_of_day(ctx.now);
    let top: Vec<Value> = ctx.ordered_tasks(None).into_iter().take(3).map(|t| ctx.task_json(&store, t)).collect();
    Ok(json!({
        "working": count("working"), "needs": count("needs"), "stuck": count("stuck"), "idle": count("idle"),
        "done_today": done_today(&store, since, None)?, "planned_today": planned_today(&store, since, None)?,
        "top": top,
        "projects": projects.iter().map(|(p, n)| json!({ "project": p, "live": n })).collect::<Vec<_>>(),
        "updated_ms": ctx.now,
    }))
}

fn steps_of(brain: &Brain) -> HashMap<String, Step> {
    brain.steps.lock().map(|s| s.clone()).unwrap_or_default()
}

pub fn projects(brain: &Brain) -> Res<Value> {
    let store = brain.reader();
    let ctx = Ctx::load_with(&store, steps_of(brain))?;
    let agents: Vec<Value> = ctx.sessions.iter().map(|s| ctx.agent(&store, s)).collect();
    let mut names: Vec<String> = ctx.sessions.iter().filter_map(|s| s.project.clone()).collect();
    names.extend(ctx.tasks.iter().filter_map(|t| t.project.clone()));
    let mut seen = HashSet::new();
    names.retain(|n| seen.insert(n.clone()));
    let since = start_of_day(ctx.now);
    let mut tiles = Vec::new();
    for p in &names {
        let mine: Vec<&Value> = agents.iter().filter(|a| a["project"].as_str() == Some(p.as_str())).collect();
        let c = |st: &str| mine.iter().filter(|a| a["state"] == st).count();
        let active: Vec<&Value> = mine.iter().copied().filter(|a| a["state"] != "idle").collect();
        let next = ctx.ordered_tasks(Some(p)).into_iter().next().map(|t| ctx.task_json(&store, t));
        tiles.push(json!({
            "project": p, "total": mine.len(), "working": c("working"), "needs": c("needs"), "stuck": c("stuck"), "idle": c("idle"),
            "done_today": done_today(&store, since, Some(p))?, "planned_today": planned_today(&store, since, Some(p))?,
            "top_active": active.iter().take(5).cloned().collect::<Vec<_>>(),
            "more_active": active.len().saturating_sub(5),
            "next": next,
        }));
    }
    tiles.sort_by_key(|t| std::cmp::Reverse(t["total"].as_u64().unwrap_or(0)));
    let mut attention: Vec<&Value> = agents.iter().filter(|a| a["state"] == "needs").collect();
    attention.extend(agents.iter().filter(|a| a["state"] == "stuck"));
    attention.extend(agents.iter().filter(|a| a["stalled"] == true && a["state"] != "needs" && a["state"] != "stuck"));
    attention.truncate(8);
    Ok(json!({ "projects": tiles, "attention": attention }))
}

/// One project's sessions, or every session when no project is given.
pub fn room(brain: &Brain, a: &Value) -> Res<Value> {
    let project = str_arg(a, "project").map(str::to_string);
    let states: Vec<String> = a
        .get("states")
        .and_then(Value::as_array)
        .map(|v| v.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
        .unwrap_or_else(|| vec!["working".into(), "needs".into(), "stuck".into()]);
    let limit = limit_arg(a, 50) as usize;
    let cursor = cursor_arg(a);
    let store = brain.reader();
    let ctx = Ctx::load_with(&store, steps_of(brain))?;
    let mine: Vec<Value> = ctx
        .sessions
        .iter()
        .filter(|s| project.as_deref().is_none_or(|p| s.project.as_deref() == Some(p)))
        .map(|s| ctx.agent(&store, s))
        .collect();
    let mut counts = serde_json::Map::new();
    for st in ["working", "needs", "stuck", "idle"] {
        counts.insert(st.into(), json!(mine.iter().filter(|a| a["state"] == st).count()));
    }
    let shown: Vec<&Value> = mine.iter().filter(|a| states.iter().any(|s| a["state"] == s.as_str())).collect();
    let page: Vec<&Value> = shown.iter().skip(cursor).take(limit).copied().collect();
    let next_cursor = (cursor + page.len() < shown.len()).then(|| (cursor + page.len()).to_string());
    let next: Vec<Value> = ctx.ordered_tasks(project.as_deref()).into_iter().take(6).map(|t| ctx.task_json(&store, t)).collect();
    Ok(json!({
        "project": project, "counts": counts, "agents": page,
        "idle_count": mine.iter().filter(|a| a["state"] == "idle").count(),
        "next": next, "next_cursor": next_cursor,
    }))
}

pub fn tasks(brain: &Brain, a: &Value) -> Res<Value> {
    let project = str_arg(a, "project").map(str::to_string);
    let limit = limit_arg(a, 50) as usize;
    let cursor = cursor_arg(a);
    let store = brain.reader();
    let ctx = Ctx::load(&store)?;
    let all = ctx.ordered_tasks(project.as_deref());
    let page: Vec<Value> = all.iter().skip(cursor).take(limit).map(|t| ctx.task_json(&store, t)).collect();
    let next_cursor = (cursor + page.len() < all.len()).then(|| (cursor + page.len()).to_string());
    Ok(json!({ "tasks": page, "total": all.len(), "next_cursor": next_cursor }))
}

pub fn timeline(brain: &Brain, a: &Value) -> Res<Value> {
    let now = now_ms();
    let from = a.get("from_ms").and_then(Value::as_i64).unwrap_or(start_of_day(now));
    let to = a.get("to_ms").and_then(Value::as_i64).unwrap_or(now + 86_400_000);
    let project = str_arg(a, "project");
    let store = brain.reader();
    let mut st = store
        .conn
        .prepare(&format!(
            "SELECT {ITEM_COLS} FROM items
             WHERE kind IN ('task','decision') AND (?3 IS NULL OR project = ?3)
               AND COALESCE(started_at, created_at) <= ?2 AND COALESCE(done_at, eta, ?2) >= ?1
             ORDER BY COALESCE(started_at, created_at) LIMIT 400"
        ))
        .map_err(e)?;
    let rows = st
        .query_map(params![from, to, project], items::row_to_item)
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    let mut lanes: Vec<(String, Vec<Value>)> = Vec::new();
    for it in rows {
        let p = it.project.clone().unwrap_or_else(|| "(none)".into());
        // Old ETAs, for the "slipping / early" ticks.
        let mut ev = store
            .conn
            .prepare_cached("SELECT payload FROM events WHERE subject = ? AND type = 'item.eta' ORDER BY seq")
            .map_err(e)?;
        let old: Vec<i64> = ev
            .query_map([format!("i:{}", it.id)], |r| r.get::<_, String>(0))
            .map_err(e)?
            .filter_map(Result::ok)
            .filter_map(|p| serde_json::from_str::<Value>(&p).ok()?["from"].as_i64())
            .collect();
        let entry = if it.kind == "decision" && it.done_at.is_some() {
            json!({ "milestone": it.status, "id": it.short, "title": clip(&it.title, 40), "at_ms": it.done_at })
        } else {
            json!({
                "id": it.short, "title": clip(&it.title, 40), "kind": it.kind, "status": it.status,
                "start_ms": it.started_at.unwrap_or(it.created_at), "eta_ms": it.eta, "done_ms": it.done_at,
                "progress": it.progress, "old_eta_ms": old,
            })
        };
        match lanes.iter_mut().find(|l| l.0 == p) {
            Some(l) => l.1.push(entry),
            None => lanes.push((p, vec![entry])),
        }
    }
    Ok(json!({ "from_ms": from, "to_ms": to, "lanes": lanes.into_iter().map(|(p, v)| json!({ "project": p, "items": v })).collect::<Vec<_>>() }))
}

/// A list argument of strings; a single string counts as a list of one.
fn list_arg(a: &Value, k: &str) -> Res<Vec<String>> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(if s.trim().is_empty() { Vec::new() } else { vec![s.clone()] }),
        Some(Value::Array(v)) => v
            .iter()
            .map(|x| x.as_str().map(str::to_string).ok_or_else(|| format!("{k} must be a list of strings")))
            .filter(|r| r.as_ref().map_or(true, |s| !s.trim().is_empty()))
            .collect(),
        Some(_) => Err(format!("{k} must be a list of strings")),
    }
}

pub fn approvals(brain: &Brain, a: &Value) -> Res<Value> {
    let project = str_arg(a, "project").map(str::to_string);
    let owner = str_arg(a, "owner").map(str::to_string);
    let per = a.get("per_status").and_then(Value::as_i64).unwrap_or(6).clamp(1, 50);
    let mut areas = list_arg(a, "areas")?;
    if let Some(one) = str_arg(a, "area") {
        areas.push(one.to_string());
    }
    let wanted = list_arg(a, "statuses")?;
    for s in &wanted {
        if !items::DECISION_STATUSES.contains(&s.as_str()) {
            return Err(format!("unknown status {s}; use {}", items::DECISION_STATUSES.join(", ")));
        }
    }
    let lane_statuses: Vec<&str> = if wanted.is_empty() {
        vec!["suggested", "approved", "building", "in_release"]
    } else {
        items::DECISION_STATUSES.iter().copied().filter(|s| wanted.iter().any(|w| w == s)).collect()
    };
    let mut store = brain.reader();
    let now = now_ms();
    let flags_list = items::audit(&mut store, project.as_deref())?;
    let mut flags: HashMap<String, Vec<&'static str>> = HashMap::new();
    for f in &flags_list {
        flags.entry(f.item.clone()).or_default().push(flag_name(f.flag));
    }
    let mut totals = serde_json::Map::new();
    let area_clause = if areas.is_empty() { String::new() } else { format!(" AND area IN ({})", vec!["?"; areas.len()].join(",")) };
    let mut st = store
        .conn
        .prepare(&format!(
            "SELECT status, COUNT(*) FROM items WHERE kind = 'decision' AND (?1 IS NULL OR project = ?1)
             AND (?2 IS NULL OR owner = ?2){area_clause} GROUP BY status"
        ))
        .map_err(e)?;
    let mut binds: Vec<rusqlite::types::Value> = vec![project.clone().into(), owner.clone().into()];
    binds.extend(areas.iter().map(|x| rusqlite::types::Value::from(x.clone())));
    let rows = st
        .query_map(rusqlite::params_from_iter(binds), |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    for s in items::DECISION_STATUSES {
        totals.insert(s.into(), json!(rows.iter().find(|r| r.0 == s).map(|r| r.1).unwrap_or(0)));
    }
    drop(st);
    let rel = Rel::load(&store.conn);
    let mut lanes = serde_json::Map::new();
    for s in lane_statuses {
        let f = items::Filter {
            kind: Some("decision"),
            project: project.as_deref(),
            statuses: vec![s],
            owner: owner.as_deref(),
            area: None,
            areas: areas.iter().map(String::as_str).collect(),
            limit: per,
            offset: 0,
        };
        let v = items::list(&mut store, &f)?;
        lanes.insert(s.into(), json!(v.iter().map(|d| decision_mini(d, &flags, now, &rel)).collect::<Vec<_>>()));
    }
    let since = start_of_day(now);
    let today_live = today_count(&store, "live", since, project.as_deref(), owner.as_deref(), &areas)?;
    let today_verified = today_count(&store, "verified", since, project.as_deref(), owner.as_deref(), &areas)?;
    let count_flag = |name: &str| flags_list.iter().filter(|f| flag_name(f.flag) == name && f.item.starts_with('D')).count();
    let waiting_n = flags_list.iter().filter(|f| f.flag == "waiting").count();
    let oldest_waiting = items::list_kind(&mut store, "decision", project.as_deref(), &["suggested"], 500)?
        .iter()
        .map(|d| (now - d.created_at) / 3_600_000)
        .max()
        .unwrap_or(0);
    Ok(json!({
        "flags": { "notlive": count_flag("notlive"), "stuck": count_flag("stuck"), "noowner": count_flag("noowner"),
                   "waiting": { "n": waiting_n, "oldest_h": oldest_waiting } },
        "totals": totals, "lanes": lanes,
        "today": { "live": today_live, "verified": today_verified },
    }))
}

/// Decisions that reached `status` since a time, with the same project, owner
/// and area filters as the lanes and totals.
fn today_count(store: &Store, status: &str, since: i64, project: Option<&str>, owner: Option<&str>, areas: &[String]) -> Res<i64> {
    let area_clause = if areas.is_empty() { String::new() } else { format!(" AND area IN ({})", vec!["?"; areas.len()].join(",")) };
    let mut binds: Vec<rusqlite::types::Value> = vec![status.to_string().into(), since.into(), project.map(str::to_string).into(), owner.map(str::to_string).into()];
    binds.extend(areas.iter().map(|x| rusqlite::types::Value::from(x.clone())));
    store
        .conn
        .query_row(
            &format!("SELECT COUNT(*) FROM items WHERE kind = 'decision' AND status = ?1 AND status_at >= ?2 AND (?3 IS NULL OR project = ?3) AND (?4 IS NULL OR owner = ?4){area_clause}"),
            rusqlite::params_from_iter(binds),
            |r| r.get(0),
        )
        .map_err(e)
}

pub fn decision(brain: &Brain, a: &Value) -> Res<Value> {
    // `id` is the request id on this socket, so the item goes in `item`.
    let id = str_arg(a, "item").or_else(|| a.get("args").and_then(|x| str_arg(x, "id"))).ok_or("item is required (for example D12)")?;
    let mut store = brain.reader();
    let d = items::find(&store.conn, id)?.ok_or(format!("no item {id}"))?;
    let now = now_ms();
    let flags_list = items::audit(&mut store, d.project.as_deref())?;
    let mut flags: HashMap<String, Vec<&'static str>> = HashMap::new();
    for f in &flags_list {
        flags.entry(f.item.clone()).or_default().push(flag_name(f.flag));
    }
    let limit = limit_arg(a, 100);
    let mut st = store
        .conn
        .prepare("SELECT ts, type, agent, session, payload FROM events WHERE subject = ? ORDER BY seq DESC LIMIT ?")
        .map_err(e)?;
    let events: Vec<Value> = st
        .query_map(params![format!("i:{}", d.id), limit], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?))
        })
        .map_err(e)?
        .filter_map(Result::ok)
        .map(|(ts, kind, agent, session, payload)| {
            let p: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
            let text = match kind.as_str() {
                "item.status" => format!("{} -> {}", p["from"].as_str().unwrap_or("?"), p["to"].as_str().unwrap_or("?")),
                "item.eta" => format!("ETA moved {}{}", p["moved"].as_str().unwrap_or(""), p["reason"].as_str().map(|r| format!(": {r}")).unwrap_or_default()),
                "item.progress" => format!("progress {}%", p["to"]),
                "item.create" => format!("created as {}", p["status"].as_str().unwrap_or("")),
                _ => kind.clone(),
            };
            json!({ "ts": ts, "kind": kind, "agent": agent.map(|a| format!("{a}{}", session.map(|s| format!(" {}", short_session(&s))).unwrap_or_default())), "text": text })
        })
        .collect();
    drop(st);
    let order = ["suggested", "approved", "building", "in_release", "live", "verified"];
    let steps_done = order.iter().position(|s| *s == d.status).map(|i| i + 1).unwrap_or(0);
    let rel = Rel::load(&store.conn);
    let mut linked = Vec::new();
    if let Some(sb) = &d.superseded_by {
        if let Some(x) = items::find(&store.conn, sb)? {
            linked.push(decision_mini(&x, &flags, now, &rel));
        }
    }
    let mut st = store
        .conn
        .prepare(&format!("SELECT {ITEM_COLS} FROM items WHERE superseded_by = ? LIMIT 20"))
        .map_err(e)?;
    for x in st.query_map([&d.id], items::row_to_item).map_err(e)?.flatten() {
        linked.push(decision_mini(&x, &flags, now, &rel));
    }
    let mut mini = decision_mini(&d, &flags, now, &rel);
    mini["title"] = json!(d.title);
    mini["detail"] = json!(d.detail);
    mini["evidence"] = json!(d.evidence);
    mini["source"] = json!(d.source);
    mini["kind"] = json!(d.kind);
    mini["reason"] = json!(d.reason);
    Ok(json!({ "decision": mini, "steps_done": steps_done, "events": events, "linked": linked }))
}

pub fn accounts(brain: &Brain) -> Res<Value> {
    let store = brain.reader();
    let now = now_ms();
    let since = start_of_day(now);
    let sessions = live_sessions(&store, now)?;
    let mut st = store
        .conn
        .prepare(
            "SELECT COALESCE(app, agent, 'unknown'), MAX(ts), COUNT(DISTINCT session), COUNT(*) FROM events
             WHERE ts >= ? AND (app IS NOT NULL OR agent IS NOT NULL) GROUP BY 1 ORDER BY 2 DESC LIMIT 50",
        )
        .map_err(e)?;
    let rows: Vec<(String, i64, i64, i64)> = st
        .query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(e)?
        .filter_map(Result::ok)
        .collect();
    let mut hours = store
        .conn
        .prepare(
            "SELECT (ts - ?1) / 3600000, COALESCE(project, '(none)'), COUNT(*) FROM events
             WHERE ts >= ?1 AND COALESCE(app, agent, 'unknown') = ?2 GROUP BY 1, 2",
        )
        .map_err(e)?;
    let mut apps = Vec::new();
    for (app, last, sess, evs) in rows {
        let mut per: Vec<(i64, serde_json::Map<String, Value>)> = Vec::new();
        for (h, p, n) in hours
            .query_map(params![since, app], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
            .map_err(e)?
            .flatten()
        {
            match per.iter_mut().find(|x| x.0 == h) {
                Some(x) => {
                    x.1.insert(p, json!(n));
                }
                None => {
                    let mut m = serde_json::Map::new();
                    m.insert(p, json!(n));
                    per.push((h, m));
                }
            }
        }
        let live = sessions.iter().filter(|s| s.app.as_deref() == Some(app.as_str()) || s.agent.as_deref() == Some(app.as_str())).count();
        apps.push(json!({
            "app": app, "label": app.split(" via ").next().unwrap_or(&app), "connected": live > 0, "live": live,
            "sessions_today": sess, "events_today": evs, "last_seen_ms": last,
            "per_hour": per.into_iter().map(|(h, m)| json!({ "h": h, "by_project": m })).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({ "apps": apps }))
}

pub fn search(brain: &Brain, a: &Value) -> Res<Value> {
    let q = str_arg(a, "q").ok_or("q is required")?.to_string();
    let project = str_arg(a, "project").map(str::to_string);
    let limit = limit_arg(a, 20);
    let t0 = Instant::now();
    let space = brain.primary();
    let qvec = brain.embed_query(space, &q)?;
    let th = crate::store::Thresholds::for_space(space);
    let mut store = brain.reader();
    let hits = store.search(space, &q, &qvec, project.as_deref(), limit as usize, Some(th.search_min))?;
    let like = format!("%{}%", q.replace('%', ""));
    let now = now_ms();
    let mut st = store
        .conn
        .prepare(&format!(
            "SELECT {ITEM_COLS} FROM items WHERE (title LIKE ?1 OR detail LIKE ?1) AND (?2 IS NULL OR project = ?2)
               AND kind != 'capture' AND (?4 OR status != 'superseded') ORDER BY status_at DESC LIMIT ?3"
        ))
        .map_err(e)?;
    let include_replaced = a.get("include_replaced").and_then(Value::as_bool).unwrap_or(false);
    let rel = Rel::load(&store.conn);
    let decisions: Vec<Value> = st
        .query_map(params![like, project, limit, include_replaced], items::row_to_item)
        .map_err(e)?
        .flatten()
        .map(|d| decision_mini(&d, &HashMap::new(), now, &rel))
        .collect();
    Ok(json!({
        "memories": hits.iter().map(|h| {
            let saved_by = h.mem.tool.clone().unwrap_or_else(|| h.mem.source.clone());
            json!({ "id": h.mem.id, "kind": h.mem.kind, "text": clip(&h.mem.text, 400), "project": h.mem.project,
                    "saved_by": saved_by, "saved_ms": h.mem.ts, "seen": h.mem.seen_count })
        }).collect::<Vec<_>>(),
        "decisions": decisions,
        "took_ms": t0.elapsed().as_millis() as u64,
    }))
}

/// The to-confirm queue (or captures in another status), optionally only
/// some confidence levels or kinds of find; `total` counts every match.
pub fn captures(brain: &Brain, a: &Value) -> Res<Value> {
    let project = str_arg(a, "project");
    let limit = limit_arg(a, 50);
    let cursor = cursor_arg(a) as i64;
    let status = str_arg(a, "status").unwrap_or("to_confirm");
    if !items::CAPTURE_STATUSES.contains(&status) {
        return Err(format!("unknown capture status {status}; use {}", items::CAPTURE_STATUSES.join(", ")));
    }
    let mut wanted: Option<Vec<&str>> = None;
    for level in list_arg(a, "confidence")? {
        let g = crate::capture::guesses_at(&level).ok_or(format!("unknown confidence {level}; use high, medium or low"))?;
        wanted.get_or_insert_with(Vec::new).extend(g);
    }
    let kinds = list_arg(a, "guess")?;
    for k in &kinds {
        if !crate::capture::GUESSES.contains(&k.as_str()) {
            return Err(format!("unknown guess {k}; use {}", crate::capture::GUESSES.join(", ")));
        }
    }
    if !kinds.is_empty() {
        let given: Vec<&str> = crate::capture::GUESSES.iter().copied().filter(|g| kinds.iter().any(|k| k == g)).collect();
        wanted = Some(match wanted {
            Some(w) => w.into_iter().filter(|g| given.contains(g)).collect(),
            None => given,
        });
    }
    let store = brain.reader();
    let (rows, total) = match &wanted {
        // Asked for kinds that can't match (say high and rule): nothing.
        Some(w) if w.is_empty() => (vec![], 0),
        _ => crate::report::captures(&store.conn, project, status, wanted.as_deref().unwrap_or(&[]), limit, cursor)?,
    };
    let n = rows.len() as i64;
    let next = (cursor + n < total).then(|| (cursor + n).to_string());
    Ok(json!({ "captures": rows.iter().map(capture_json).collect::<Vec<_>>(), "total": total, "next_cursor": next }))
}

/// What reached its goal on a day, per project.
pub fn done(brain: &Brain, a: &Value) -> Res<Value> {
    let now = now_ms();
    let day = crate::report::parse_day(str_arg(a, "day"), now)?;
    let mut areas = list_arg(a, "areas")?;
    if let Some(one) = str_arg(a, "area") {
        areas.push(one.to_string());
    }
    let store = brain.reader();
    let rows = crate::report::done(&store.conn, &day, str_arg(a, "project"), &areas)?;
    let mut projects: Vec<(String, Vec<Value>)> = Vec::new();
    for it in &rows {
        let p = it.project.clone().unwrap_or_else(|| "(none)".into());
        let v = json!({ "id": it.short, "kind": it.kind, "short": clip(&it.title, 40), "title": it.title, "status": it.status,
                        "area": it.area, "owner": it.owner, "release": it.release, "status_ms": it.status_at });
        match projects.iter_mut().find(|x| x.0 == p) {
            Some(x) => x.1.push(v),
            None => projects.push((p, vec![v])),
        }
    }
    Ok(json!({
        "day": day.name,
        "projects": projects.into_iter().map(|(p, v)| json!({ "project": p, "items": v })).collect::<Vec<_>>(),
        "total": rows.len(),
    }))
}

/// The daily report's data for a day.
pub fn report(brain: &Brain, a: &Value) -> Res<Value> {
    let now = now_ms();
    let day = crate::report::parse_day(str_arg(a, "day"), now)?;
    let store = brain.reader();
    let rel = Rel::load(&store.conn);
    let late = crate::report::late(&store.conn, now)?;
    let (caps, n_caps) = crate::report::to_confirm(&store.conn, None, 50, 0)?;
    let count = |d: &crate::report::Day| -> Res<serde_json::Map<String, Value>> {
        let mut m = serde_json::Map::new();
        for it in crate::report::done(&store.conn, d, None, &[])? {
            let p = it.project.clone().unwrap_or_else(|| "(none)".into());
            let n = m.get(&p).and_then(Value::as_i64).unwrap_or(0) + 1;
            m.insert(p, json!(n));
        }
        Ok(m)
    };
    let prev = crate::report::parse_day(None, day.start - 1)?;
    Ok(json!({
        "day": day.name,
        "generated_ms": now,
        "late": late.iter().map(|d| decision_mini(d, &HashMap::new(), now, &rel)).collect::<Vec<_>>(),
        "to_confirm": caps.iter().map(capture_json).collect::<Vec<_>>(),
        "to_confirm_total": n_caps,
        "done": count(&day)?,
        "done_prev": count(&prev)?,
    }))
}

/// Run one UI request; replies are capped at 256 KB.
pub fn handle(brain: &Brain, op: &str, a: &Value) -> Result<Value, String> {
    let v = match op {
        "ui.summary" => summary(brain)?,
        "ui.projects" => projects(brain)?,
        "ui.room" => room(brain, a)?,
        "ui.tasks" => tasks(brain, a)?,
        "ui.timeline" => timeline(brain, a)?,
        "ui.approvals" => approvals(brain, a)?,
        "ui.decision" => decision(brain, a)?,
        "ui.accounts" => accounts(brain)?,
        "ui.search" => search(brain, a)?,
        "ui.captures" => captures(brain, a)?,
        "ui.done" => done(brain, a)?,
        "ui.report" => report(brain, a)?,
        other => return Err(format!("unknown op {other}")),
    };
    let size = v.to_string().len();
    if size > MAX_REPLY {
        return Err(format!("reply too large ({size} bytes); narrow it with project, limit or cursor"));
    }
    Ok(v)
}

// ---------------------------------------------------------------------------
// Push stream
// ---------------------------------------------------------------------------

/// One subscriber: its topics and the channel to its connection.
struct Sub {
    topics: HashSet<String>,
    tx: Sender<Value>,
}

/// Fan-out of pushes to UI subscribers.
#[derive(Default)]
pub struct Bus {
    subs: Mutex<Vec<Sub>>,
}

impl Bus {
    pub fn subscribe(&self, topics: Vec<String>) -> Receiver<Value> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.subs.lock().unwrap_or_else(|p| p.into_inner()).push(Sub { topics: topics.into_iter().collect(), tx });
        rx
    }

    fn publish(&self, topic: &str, msg: Value) {
        let mut subs = self.subs.lock().unwrap_or_else(|p| p.into_inner());
        subs.retain(|s| !s.topics.contains(topic) || s.tx.send(msg.clone()).is_ok());
    }

    fn has_subscribers(&self) -> bool {
        !self.subs.lock().unwrap_or_else(|p| p.into_inner()).is_empty()
    }
}

fn topic_of(push: &str) -> &'static str {
    match push {
        "now.session" | "now.gone" | "now.step" => "now",
        "task.update" => "task",
        "decision.status" | "ask.update" | "capture.new" | "capture.update" => "decision",
        "audit.flag" => "audit",
        _ => "summary",
    }
}

/// The daemon's push loop: every 250 ms, read what changed in the event log
/// and on the board (including writes from other processes), coalesce it per
/// subject (at most 4 pushes a second each), and send the summary at most
/// once a second when it changed.
pub fn run_push_loop(brain: Arc<Brain>, bus: Arc<Bus>) {
    let mut last_seq: i64 = brain.reader().conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0)).unwrap_or(0);
    let mut last_tick = now_ms();
    let mut last_summary = String::new();
    let mut last_summary_at = Instant::now() - Duration::from_secs(2);
    let mut live: HashSet<String> = HashSet::new();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        if !bus.has_subscribers() {
            last_seq = brain.reader().conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0)).unwrap_or(last_seq);
            last_tick = now_ms();
            continue;
        }
        let now = now_ms();
        let mut pending: Vec<(String, Value)> = Vec::new(); // (subject, msg), latest wins
        let mut push = |subject: String, msg: Value| match pending.iter_mut().find(|p| p.0 == subject) {
            Some(p) => p.1 = msg,
            None => pending.push((subject, msg)),
        };
        {
            let store = brain.reader();
            // New events.
            let rows: Vec<(i64, i64, String, Option<String>, Option<String>, String)> = store
                .conn
                .prepare_cached("SELECT seq, ts, type, project, subject, payload FROM events WHERE seq > ? ORDER BY seq LIMIT 2000")
                .and_then(|mut st| {
                    st.query_map([last_seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
                        .map(|it| it.filter_map(Result::ok).collect())
                })
                .unwrap_or_default();
            if let Some(l) = rows.last() {
                last_seq = l.0;
            }
            if let Ok(ctx) = Ctx::load_with(&store, steps_of(&brain)) {
                let flags: HashMap<String, Vec<&'static str>> = HashMap::new();
                let rel = if rows.iter().any(|r| r.2.starts_with("item.")) { Rel::load(&store.conn) } else { Rel::default() };
                for (_, ts, kind, project, subject, payload) in &rows {
                    if kind.starts_with("item.") {
                        let Some(id) = subject.as_deref().and_then(|s| s.strip_prefix("i:")) else { continue };
                        let Ok(Some(it)) = items::find(&store.conn, id) else { continue };
                        let (ptype, data) = match it.kind.as_str() {
                            "task" => ("task.update", ctx.task_json(&store, &it)),
                            "ask" => ("ask.update", decision_mini(&it, &flags, now, &rel)),
                            "capture" if kind == "item.create" => ("capture.new", capture_json(&it)),
                            "capture" => ("capture.update", capture_json(&it)),
                            _ => {
                                let mut d = decision_mini(&it, &flags, now, &rel);
                                if kind == "item.status" {
                                    let p: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
                                    d["prev_status"] = p["from"].clone();
                                }
                                ("decision.status", d)
                            }
                        };
                        push(format!("i:{id}"), json!({ "push": ptype, "ts": ts, "project": project, "data": data }));
                    } else if kind == "audit.flag" {
                        let p: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
                        push(subject.clone().unwrap_or_default(), json!({ "push": "audit.flag", "ts": ts, "project": project, "data": { "item": p["item"], "flag": p["flag"] } }));
                    }
                }
                // Steps: each session's newest, at most once every 2 s.
                {
                    let mut steps = brain.steps.lock().unwrap_or_else(|p| p.into_inner());
                    for (session, st) in steps.iter_mut() {
                        if st.ms > st.pushed_ms && now - st.pushed_at >= 2000 {
                            st.pushed_ms = st.ms;
                            st.pushed_at = now;
                            let name = ctx
                                .sessions
                                .iter()
                                .find(|s| &s.session == session)
                                .map(|s| format!("{} {}", s.agent.as_deref().unwrap_or("agent"), short_session(&s.session)))
                                .unwrap_or_else(|| format!("claude-code {}", short_session(session)));
                            push(format!("step:{session}"), json!({ "push": "now.step", "ts": st.ms, "project": st.project,
                                "data": { "session": session, "name": name, "project": st.project, "step": st.step, "step_ms": st.ms } }));
                        }
                    }
                }
                // Board changes: sessions seen since the last tick, and ones that left.
                for s in ctx.sessions.iter().filter(|s| s.last_seen > last_tick) {
                    push(format!("s:{}", s.session), json!({ "push": "now.session", "ts": s.last_seen, "project": s.project, "data": ctx.agent(&store, s) }));
                }
                let current: HashSet<String> = ctx.sessions.iter().map(|s| s.session.clone()).collect();
                for gone in live.difference(&current) {
                    push(format!("s:{gone}"), json!({ "push": "now.gone", "ts": now, "project": null, "data": { "session": gone } }));
                }
                live = current;
            }
        }
        last_tick = now;
        for (_, msg) in pending {
            let t = topic_of(msg["push"].as_str().unwrap_or(""));
            bus.publish(t, msg);
        }
        if last_summary_at.elapsed() >= Duration::from_secs(1) {
            if let Ok(s) = summary(&brain) {
                let mut cmp = s.clone();
                cmp["updated_ms"] = json!(0);
                let key = cmp.to_string();
                if key != last_summary {
                    last_summary = key;
                    last_summary_at = Instant::now();
                    bus.publish("summary", json!({ "push": "summary", "ts": now, "project": null, "data": s }));
                }
            }
        }
    }
}
