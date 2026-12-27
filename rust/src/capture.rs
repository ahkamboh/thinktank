//! Auto-capture: at the end of each turn the Stop hook hands the session's
//! transcript to the daemon, which reads only the new lines in the
//! background and queues decisions nobody saved as captures (C12, status
//! `to_confirm`) with the words, the session and the time.
//!
//! Who counts: only the user's own words approve or set a rule (a short
//! "yes / go ahead / no, because" right after the assistant proposed
//! something, or "from now on", "never", "always", "we decided"), including
//! lines dictated on a voice call. Decisions teammates relay between sessions
//! are always `peer`. Text inside a voice call record is `voice-record`, low
//! confidence. Tool results, file contents and other background blocks
//! (system notes, task notices) are never a source. Anything close to a
//! decision, capture or memory that is already stored is skipped; something
//! related to an existing decision is queued with "may replace D12". Secrets
//! and personal details are masked before anything is stored. Local rules
//! plus the embedding model only.
//!
//! A person or agent confirms a capture with `decision_suggest {from_capture}`
//! or dismisses it with `item_update {status: dismissed}`. `thinktank capture
//! off` (tt_meta.capture = off) turns it all off.

use crate::format::clip;
use crate::ingest::{self, Turn};
use crate::items::{self, NewItem};
use crate::js::{self, now_ms};
use crate::ledger::{self, Ident};
use crate::redact::redact_secrets;
use crate::store::Res;
use crate::tools::Brain;
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// At or above this cosine the thing is already saved.
pub const SAVED_SIM: f64 = 0.85;
/// At or above this cosine (and below SAVED_SIM) a capture may replace that decision.
pub const RELATED_SIM: f64 = 0.60;
/// The most a scan reads at once.
const MAX_READ: u64 = 8 * 1024 * 1024;
/// On first sight of a transcript, only its tail (the turn that just ended).
const FIRST_WINDOW: u64 = 2 * 1024 * 1024;
/// Teammate messages and voice records: at most this many captures each.
const PEER_MAX: usize = 2;
/// Quotes are kept this short.
const QUOTE_MAX: usize = 200;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

pub fn enabled(conn: &Connection) -> bool {
    ledger::meta_get(conn, "capture").as_deref() != Some("off")
}

/// One transcript to look at.
#[derive(Debug, Clone)]
pub struct Job {
    pub path: PathBuf,
    /// The session the hook ran in (what its own items carry).
    pub session: Option<String>,
    pub project: Option<String>,
}

/// Something worth confirming.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub statement: String,
    pub quote: String,
    /// approval, decline, rule, decision, peer or voice-record
    pub guess: &'static str,
    /// "user", or the teammate who said it
    pub from: String,
    pub ts: i64,
    pub session: Option<String>,
    pub project: Option<String>,
}

struct Pats {
    rule: Regex,
    strong_rule: Regex,
    peer: Regex,
    attr_name: Regex,
    attr_from: Regex,
    voice_prefix: Regex,
    voice_tag: Regex,
    email: Regex,
    phone: [Regex; 3],
    card: Regex,
    iban: Regex,
    acct_id: Regex,
    long_digits: Regex,
    hex: Regex,
    b64: Regex,
    password: Regex,
}

fn pats() -> &'static Pats {
    static P: OnceLock<Pats> = OnceLock::new();
    P.get_or_init(|| Pats {
        rule: Regex::new(r"(?i)(?-u:\b)(from now on|going forward|never|always|rule|policy|every time|decided|decide|decision|approved?|must not|don't ever|do not ever)(?-u:\b)").expect("rule"),
        strong_rule: Regex::new(r"(?i)(?-u:\b)(from now on|going forward|never|always|rule|policy|every time|must not|don't ever|do not ever)(?-u:\b)").expect("strong rule"),
        peer: Regex::new(r"(?i)(?-u:\b)(approved|decided|decision|agreed|said yes|signed off|go-ahead|from now on|going forward|never|always)(?-u:\b)").expect("peer"),
        attr_name: Regex::new(r#"from-name="([^"]*)""#).expect("name"),
        attr_from: Regex::new(r#"from="([^"]*)""#).expect("from"),
        voice_prefix: Regex::new(r"(?i)^spoken on a voice call(?-u:\b)[^:\n]*:?[ \t]*\n?").expect("voice prefix"),
        voice_tag: Regex::new(r"(?i)^voice[-_ ]?call[-_ ]?record$").expect("voice tag"),
        email: Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}").expect("email"),
        phone: [
            Regex::new(r"\+\d[\d \t().-]{6,}\d").expect("phone intl"),
            Regex::new(r"(?-u:\b)0\d{2,4}[ .-]?\d{6,8}(?-u:\b)").expect("phone local"),
            Regex::new(r"\(?(?-u:\b)\d{3}\)?[ .-]\d{3}[ .-]\d{4}(?-u:\b)").expect("phone 3-3-4"),
        ],
        card: Regex::new(r"(?-u:\b)(?:\d[ -]?){12,18}\d(?-u:\b)").expect("card"),
        iban: Regex::new(r"(?-u:\b)[A-Z]{2}\d{2}[A-Z0-9]{11,30}(?-u:\b)").expect("iban"),
        acct_id: Regex::new(r"(?-u:\b)[A-Za-z]{1,6}[-_]?\d{6,}(?-u:\b)").expect("account id"),
        long_digits: Regex::new(r"(?-u:\b)\d{8,}(?-u:\b)").expect("digits"),
        hex: Regex::new(r"(?-u:\b)[0-9a-fA-F]{24,}(?-u:\b)").expect("hex"),
        b64: Regex::new(r"(?-u:\b)[A-Za-z0-9+/]{32,}={0,2}").expect("base64"),
        password: Regex::new(r"(?i)(?-u:\b)(password|passcode|passwd|pwd|pin)(?-u:\b)(\s*(?:is|was|=|:)\s*)\S+").expect("password"),
    })
}

fn luhn(digits: &str) -> bool {
    let d: Vec<u32> = digits.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&d.len()) {
        return false;
    }
    let sum: u32 = d.iter().rev().enumerate().map(|(i, &x)| if i % 2 == 1 { let y = x * 2; if y > 9 { y - 9 } else { y } } else { x }).sum();
    sum % 10 == 0
}

/// Mask secrets (the shared redactor) and personal details (emails, phone
/// numbers, card and account numbers, ids, long hex or base64, passwords)
/// before a capture is stored.
pub fn scrub(text: &str) -> String {
    let p = pats();
    let mut t = redact_secrets(text).text;
    t = p.password.replace_all(&t, "${1}${2}[REDACTED:password]").into_owned();
    t = p.email.replace_all(&t, "[REDACTED:email]").into_owned();
    t = p.iban.replace_all(&t, "[REDACTED:account]").into_owned();
    t = p.card
        .replace_all(&t, |c: &regex::Captures| if luhn(&c[0]) { "[REDACTED:card]".to_string() } else { c[0].to_string() })
        .into_owned();
    for re in &p.phone {
        t = re.replace_all(&t, "[REDACTED:phone]").into_owned();
    }
    t = p.hex.replace_all(&t, "[REDACTED:hex]").into_owned();
    t = p.b64
        .replace_all(&t, |c: &regex::Captures| {
            let s = &c[0];
            let mixed = s.bytes().any(|b| b.is_ascii_digit()) && s.bytes().any(|b| b.is_ascii_uppercase()) && s.bytes().any(|b| b.is_ascii_lowercase());
            if mixed { "[REDACTED:secret]".to_string() } else { s.to_string() }
        })
        .into_owned();
    t = p.acct_id.replace_all(&t, "[REDACTED:id]").into_owned();
    p.long_digits.replace_all(&t, "[REDACTED:number]").into_owned()
}

/// Remove every `<tag ...>...</tag>`, `<tag/>` and `<!-- -->` block from a
/// user message, returning the user's own words and the blocks as
/// (tag name, attributes, body).
pub fn split_blocks(text: &str) -> (String, Vec<(String, String, String)>) {
    let mut rest = String::new();
    let mut blocks = Vec::new();
    let mut i = 0;
    let b = text.as_bytes();
    while i < b.len() {
        let Some(off) = text[i..].find('<') else {
            rest.push_str(&text[i..]);
            break;
        };
        let lt = i + off;
        rest.push_str(&text[i..lt]);
        let after = &text[lt + 1..];
        if let Some(body) = after.strip_prefix("!--") {
            match body.find("-->") {
                Some(end) => i = lt + 4 + end + 3,
                None => i = text.len(),
            }
            continue;
        }
        let name: String = after.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')).collect();
        let Some(gt) = after.find('>') else {
            rest.push('<');
            i = lt + 1;
            continue;
        };
        if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
            rest.push('<');
            i = lt + 1;
            continue;
        }
        let open_end = lt + 1 + gt + 1;
        let attrs = after[name.len()..gt].trim_end_matches('/').to_string();
        if after[..gt].ends_with('/') {
            i = open_end;
            continue;
        }
        let close = format!("</{name}>");
        match text[open_end..].find(&close) {
            Some(c) => {
                blocks.push((name.clone(), attrs, text[open_end..open_end + c].to_string()));
                i = open_end + c + close.len();
            }
            None => i = open_end,
        }
    }
    (rest, blocks)
}

/// Where a turn came from.
#[derive(Debug, Clone, PartialEq)]
pub enum Src {
    /// The user's own words, or the assistant's reply.
    Own,
    /// A message relayed from another session, with its sender.
    Peer(String),
    /// Text inside a voice call record.
    Voice,
}

fn machine_words(t: &str) -> bool {
    t.starts_with("Caveat:")
        || t.starts_with("[Request interrupted")
        || t.starts_with("This session is being continued")
        || t.starts_with("Base directory for this skill")
        || t.starts_with("Stop hook feedback")
}

/// The turns in one Claude Code user line: the user's own words, plus any
/// relayed messages and voice call records found in it. A line holding a
/// tool result (tool output, file contents) gives nothing.
fn user_line(d: &Value) -> Vec<(Turn, Src)> {
    let content = &d["message"]["content"];
    let raw = match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            if parts.iter().any(|p| matches!(p["type"].as_str(), Some("tool_result" | "tool_use" | "document" | "image"))) {
                return vec![];
            }
            parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n")
        }
        _ => return vec![],
    };
    let p = pats();
    let turn = |role: &str, text: String| Turn {
        role: role.into(),
        text,
        session: d["sessionId"].as_str().map(str::to_string),
        project: ingest::project_of(d["cwd"].as_str()),
        model: None,
        ts: ingest::parse_ts(&d["timestamp"]),
    };
    let (rest, blocks) = split_blocks(&raw);
    let mut out = Vec::new();
    let words = js::trim(&rest);
    let words = js::trim(p.voice_prefix.replace(words, "").as_ref()).to_string();
    if !words.is_empty() && !machine_words(&words) {
        out.push((turn("user", words), Src::Own));
    }
    for (name, attrs, body) in blocks {
        let body = js::trim(&body).to_string();
        if body.is_empty() {
            continue;
        }
        if name == "cross-session-message" {
            let from = p
                .attr_name
                .captures(&attrs)
                .or_else(|| p.attr_from.captures(&attrs))
                .map(|m| m[1].to_string())
                .unwrap_or_else(|| "another session".into());
            out.push((turn("peer", body), Src::Peer(from)));
        } else if p.voice_tag.is_match(&name) {
            out.push((turn("voice", body), Src::Voice));
        }
    }
    out
}

/// Turns from transcript lines, each with where it came from.
pub fn parse_lines(text: &str) -> Vec<(Turn, Src)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Ok(d) = serde_json::from_str::<Value>(line) else { continue };
        if d["type"] == "user" {
            if d["isMeta"] == json!(true) || d["isSidechain"] == json!(true) {
                continue;
            }
            out.extend(user_line(&d));
        } else if let Some(t) = ingest::parse_line(line) {
            // Assistant replies, and Codex's user and assistant messages.
            out.push((t, Src::Own));
        }
    }
    out
}

/// Sentences in relayed or recorded text that state a decision.
fn decision_sentences(text: &str) -> Vec<String> {
    let p = pats();
    let safe = redact_secrets(text).text;
    let mut out = Vec::new();
    for line in safe.lines() {
        for s in crate::extract::split_sentences(line) {
            let s = js::trim(&s).trim_start_matches(['-', '*', ' ']).to_string();
            let len = js::len16(&s);
            if out.len() >= PEER_MAX || !(20..=300).contains(&len) || s.ends_with('?') || !p.peer.is_match(&s) {
                continue;
            }
            out.push(s.replace("**", "").replace('`', ""));
        }
    }
    out
}

/// Everything in these turns worth confirming (before the "already saved" check).
pub fn find_all(turns: &[(Turn, Src)]) -> Vec<Found> {
    let p = pats();
    let mut out = Vec::new();
    // Only the user's own words approve or set a rule, through ingest's rules.
    let own: Vec<Turn> = turns.iter().filter(|(_, s)| *s == Src::Own).map(|(t, _)| t.clone()).collect();
    let pl = ingest::plan(&own);
    for (prop, approved, words, t) in pl.decisions {
        out.push(Found {
            statement: prop,
            quote: words,
            guess: if approved { "approval" } else { "decline" },
            from: "user".into(),
            ts: t.ts,
            session: t.session.clone(),
            project: t.project.clone(),
        });
    }
    for (t, cands) in pl.memories {
        for c in cands {
            if !p.rule.is_match(&c.text) {
                continue;
            }
            out.push(Found {
                statement: c.text.clone(),
                quote: c.text.clone(),
                guess: if p.strong_rule.is_match(&c.text) { "rule" } else { "decision" },
                from: "user".into(),
                ts: t.ts,
                session: t.session.clone(),
                project: t.project.clone(),
            });
        }
    }
    // Relayed messages are always peer; voice call records are low confidence.
    for (t, src) in turns {
        let (guess, from) = match src {
            Src::Own => continue,
            Src::Peer(f) => ("peer", f.clone()),
            Src::Voice => ("voice-record", "voice call record".to_string()),
        };
        for s in decision_sentences(&t.text) {
            out.push(Found { statement: s.clone(), quote: s, guess, from: from.clone(), ts: t.ts, session: t.session.clone(), project: t.project.clone() });
        }
    }
    out
}

/// How much a find can be trusted.
pub fn confidence(guess: &str) -> &'static str {
    match guess {
        "approval" | "decline" | "rule" => "high",
        "voice-record" => "low",
        _ => "medium",
    }
}

/// Read complete lines from `from`; returns the text and the new offset.
fn read_lines(path: &Path, from: u64, max: u64) -> std::io::Result<(String, u64)> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf)?;
    match buf.iter().rposition(|&b| b == b'\n') {
        Some(i) => Ok((String::from_utf8_lossy(&buf[..=i]).into_owned(), from + i as u64 + 1)),
        // One line longer than the whole window (tool output): skip it.
        None if buf.len() as u64 == max => Ok((String::new(), from + max)),
        None => Ok((String::new(), from)),
    }
}

/// The new turns of a transcript since the last scan, and the offset to store.
fn new_turns(path: &Path, prev: Option<u64>) -> std::io::Result<(Vec<(Turn, Src)>, u64)> {
    let size = std::fs::metadata(path)?.len();
    match prev {
        Some(off) if off <= size => {
            let (text, end) = read_lines(path, off, MAX_READ)?;
            Ok((parse_lines(&text), end))
        }
        // First sight (or the file was replaced): only the turn that just
        // ended, from the assistant message before the last user message.
        _ => {
            let start = size.saturating_sub(FIRST_WINDOW);
            let (mut text, end) = read_lines(path, start, FIRST_WINDOW + 1)?;
            if start > 0 {
                text = text.split_once('\n').map(|x| x.1.to_string()).unwrap_or_default();
            }
            let turns = parse_lines(&text);
            let last_user = turns.iter().rposition(|(t, s)| *s == Src::Own && t.role == "user");
            let from = match last_user {
                Some(i) => turns[..i].iter().rposition(|(t, s)| *s == Src::Own && t.role == "assistant").unwrap_or(i),
                None => turns.len(),
            };
            Ok((turns[from..].to_vec(), end))
        }
    }
}

/// The stored decision or capture closest to a vector: (short, kind, status, cosine).
fn best_item(conn: &Connection, v: &[f32]) -> Res<Option<(String, String, String, f64)>> {
    let mut st = conn
        .prepare_cached("SELECT kind, num, status, embedding FROM items WHERE kind IN ('decision', 'capture') AND embedding IS NOT NULL")
        .map_err(e)?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Vec<u8>>(3)?)))
        .map_err(e)?;
    let mut best: Option<(String, String, String, f64)> = None;
    for row in rows {
        let (kind, num, status, blob) = row.map_err(e)?;
        let c = items::cosine(v, &crate::embed::from_blob(&blob));
        if best.as_ref().is_none_or(|b| c > b.3) {
            let short = format!("{}{num}", if kind == "capture" { 'C' } else { 'D' });
            best = Some((short, kind, status, c));
        }
    }
    Ok(best)
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3))
}

/// Queue one find unless it is already saved. Returns the capture's id.
fn queue(brain: &Brain, job: &Job, f: &Found) -> Res<Option<String>> {
    let session = job.session.clone().or(f.session.clone());
    let statement = clip(&scrub(&f.statement), 300);
    let quote = clip(&scrub(&f.quote), QUOTE_MAX);
    let idem = format!("capture:{}:{}:{:x}", session.as_deref().unwrap_or(""), f.ts, fnv(&statement));
    if ledger::idem_reply(&brain.reader().conn, &idem)?.is_some() {
        return Ok(None);
    }
    let v = brain.embed_doc_primary(&statement)?;
    let best = {
        let mut r = brain.reader();
        let best = best_item(&r.conn, &v)?;
        if best.as_ref().is_some_and(|b| b.3 >= SAVED_SIM) {
            return Ok(None);
        }
        if r.nearest_active(brain.primary(), &v)?.is_some_and(|(_, c)| c >= SAVED_SIM) {
            return Ok(None);
        }
        best
    };
    let may_replace = best
        .filter(|b| b.1 == "decision" && b.3 >= RELATED_SIM && !matches!(b.2.as_str(), "declined" | "superseded"))
        .map(|b| b.0);
    let who = Ident { agent: Some("thinktank-capture".into()), app: Some("thinktank".into()), session, ..Default::default() };
    let file = job.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut store = brain.store();
    let project = f.project.clone().or(job.project.clone()).map(|p| store.resolve_project(&p));
    let n = NewItem {
        kind: "capture".into(),
        project,
        title: statement,
        detail: Some(f.guess.into()),
        status: "to_confirm".into(),
        source: Some(format!("{file}#{}", f.ts)),
        link: may_replace,
        from_who: Some(f.from.clone()),
        evidence: Some(quote),
        embedding: Some(crate::embed::to_blob(&v)),
        created_at: Some(f.ts),
        ..Default::default()
    };
    store.tx(|s| items::insert(&s.conn, &who, &n, Some(&idem), "").map(|(it, _)| Some(it.short)))
}

/// Read a transcript's new lines and queue what nobody saved. Returns the new capture ids.
pub fn scan(brain: &Brain, job: &Job) -> Res<Vec<String>> {
    if !enabled(&brain.reader().conn) {
        return Ok(vec![]);
    }
    let key = format!("capture:{}", job.path.display());
    let prev: Option<i64> = brain
        .reader()
        .conn
        .query_row("SELECT offset FROM ingest_files WHERE path = ?", [&key], |r| r.get(0))
        .ok();
    let size = std::fs::metadata(&job.path).map_err(e)?.len();
    if prev.is_some_and(|o| o as u64 == size) {
        return Ok(vec![]);
    }
    let (turns, end) = new_turns(&job.path, prev.map(|o| o as u64)).map_err(e)?;
    let mut made = Vec::new();
    for f in find_all(&turns) {
        if let Some(id) = queue(brain, job, &f)? {
            made.push(id);
        }
    }
    let s = brain.store();
    s.conn
        .execute(
            "INSERT INTO ingest_files (path, source, size, mtime, offset, lines, saved, updated_at)
             VALUES (?, 'capture', ?, 0, ?, ?, ?, ?)
             ON CONFLICT(path) DO UPDATE SET size = excluded.size, offset = excluded.offset,
               lines = lines + excluded.lines, saved = saved + excluded.saved, updated_at = excluded.updated_at",
            rusqlite::params![key, size as i64, end as i64, turns.len() as i64, made.len() as i64, now_ms()],
        )
        .map_err(e)?;
    Ok(made)
}

/// What a session leaves open: items it made with no owner, and its unconfirmed captures.
pub fn warn(conn: &Connection, sessions: &[String]) -> Res<Value> {
    if sessions.is_empty() {
        return Ok(json!({ "no_owner": [], "to_confirm": [] }));
    }
    let marks = vec!["?"; sessions.len()].join(",");
    let shorts = |sql: &str| -> Res<Vec<String>> {
        let mut st = conn.prepare(sql).map_err(e)?;
        let rows = st
            .query_map(rusqlite::params_from_iter(sessions.iter()), |r| Ok(format!("{}{}", r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(rows)
    };
    let no_owner = shorts(&format!(
        "SELECT CASE kind WHEN 'ask' THEN 'A' ELSE 'D' END, num FROM items
         WHERE session IN ({marks}) AND owner IS NULL
           AND ((kind = 'decision' AND status IN ('approved', 'waiting', 'building', 'in_release')) OR (kind = 'ask' AND status = 'open'))
         ORDER BY num LIMIT 20"
    ))?;
    let to_confirm = shorts(&format!(
        "SELECT 'C', num FROM items WHERE kind = 'capture' AND status = 'to_confirm' AND session IN ({marks}) ORDER BY num LIMIT 20"
    ))?;
    Ok(json!({ "no_owner": no_owner, "to_confirm": to_confirm }))
}

/// The Stop hook's warning for a `warn` reply, or None when there is nothing to say.
pub fn warn_text(w: &Value) -> Option<String> {
    let list = |k: &str| -> Vec<String> { w[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default() };
    let (no_owner, to_confirm) = (list("no_owner"), list("to_confirm"));
    let mut parts = Vec::new();
    if !no_owner.is_empty() {
        let n = no_owner.len();
        parts.push(format!("{n} open item{} with no owner ({})", if n == 1 { "" } else { "s" }, no_owner.join(", ")));
    }
    if !to_confirm.is_empty() {
        let n = to_confirm.len();
        parts.push(format!("{n} decision{} to confirm ({})", if n == 1 { "" } else { "s" }, to_confirm.join(", ")));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "thinktank: this session has {}. Set an owner with item_update, confirm with decision_suggest from_capture, or dismiss with item_update status dismissed.",
        parts.join(" and ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cc(kind: &str, content: Value, ts: &str) -> String {
        json!({ "type": kind, "sessionId": "s1", "cwd": "/w/demo", "timestamp": ts, "message": { "role": kind, "content": content } }).to_string()
    }

    fn txt(kind: &str, text: &str, ts: &str) -> String {
        cc(kind, json!(text), ts)
    }

    #[test]
    fn finds_approvals_rules_and_peer_decisions() {
        let lines = [
            txt("assistant", "The settings page is done. Should I add dark mode to it next?", "2026-01-02T10:00:00.000Z"),
            txt("user", "yes go ahead", "2026-01-02T10:00:05.000Z"),
            txt("user", "From now on, never deploy on Fridays.", "2026-01-02T10:01:00.000Z"),
            txt("user", "thanks, that looks fine", "2026-01-02T10:02:00.000Z"),
            txt("user", "<cross-session-message from=\"local_x\" from-name=\"release team\">\nStatus update.\nDecided: the export uses CSV with a UTF-8 BOM.\nCan you check it?\n</cross-session-message>", "2026-01-02T10:03:00.000Z"),
        ]
        .join("\n");
        let turns = parse_lines(&lines);
        assert_eq!(turns.iter().filter(|(_, s)| matches!(s, Src::Peer(_))).count(), 1);
        let found = find_all(&turns);
        let guesses: Vec<&str> = found.iter().map(|f| f.guess).collect();
        assert_eq!(guesses, vec!["approval", "rule", "peer"], "{found:#?}");
        assert!(found[0].statement.contains("dark mode"));
        assert_eq!(found[0].quote, "yes go ahead");
        assert_eq!(found[2].from, "release team");
        assert!(found[2].statement.contains("CSV"));
        assert_eq!(found[1].project.as_deref(), Some("demo"));
    }

    #[test]
    fn who_can_approve() {
        let ask = txt("assistant", "Tests pass. Should I merge the billing branch now?", "2026-01-02T10:00:00.000Z");
        // A dictated voice line is the user's own words.
        let voice_line = [ask.clone(), txt("user", "Spoken on a voice call: yes go ahead", "2026-01-02T10:00:05.000Z")].join("\n");
        let f = find_all(&parse_lines(&voice_line));
        assert_eq!(f.iter().map(|x| x.guess).collect::<Vec<_>>(), vec!["approval"], "{f:#?}");
        // A relayed "yes" never approves.
        let relayed = [ask.clone(), txt("user", "<cross-session-message from-name=\"ops\">yes go ahead</cross-session-message>", "2026-01-02T10:00:05.000Z")].join("\n");
        assert!(find_all(&parse_lines(&relayed)).is_empty());
        // Background blocks and tool results are never a source.
        let background = [
            ask.clone(),
            txt("user", "<system-reminder>From now on, never deploy on Fridays.</system-reminder>", "2026-01-02T10:00:05.000Z"),
            txt("user", "<task-notification>yes go ahead</task-notification>", "2026-01-02T10:00:06.000Z"),
            cc("user", json!([{ "type": "tool_result", "content": "From now on, never deploy on Fridays." }]), "2026-01-02T10:00:07.000Z"),
            cc("user", json!([{ "type": "text", "text": "From now on, always run the tests." }, { "type": "tool_result", "content": "x" }]), "2026-01-02T10:00:08.000Z"),
        ]
        .join("\n");
        assert!(find_all(&parse_lines(&background)).is_empty(), "{:#?}", find_all(&parse_lines(&background)));
        // A voice call record is low confidence, never an approval.
        let record = [ask, txt("user", "<VoiceCallRecord>yes go ahead. We decided the pricing page ships on Monday.</VoiceCallRecord>", "2026-01-02T10:00:05.000Z")].join("\n");
        let f = find_all(&parse_lines(&record));
        assert_eq!(f.iter().map(|x| x.guess).collect::<Vec<_>>(), vec!["voice-record"], "{f:#?}");
        assert_eq!(confidence(f[0].guess), "low");
        assert!(f[0].statement.contains("pricing page"));
    }

    #[test]
    fn scrub_masks_secrets_and_personal_details() {
        // Fake values, built from pieces so no whole token sits in the source.
        let pem = |edge: &str| format!("-----{edge} RSA PRIVATE {}-----", "KEY");
        let raw = [
            format!("slack {}-123456789012-abcdefghijkl", ["xo", "xb"].concat()),
            "key sk-ant-REDACTEDREDACTEDREDACTED12".to_string(),
            format!("gh {}_abcdefghijklmnopqrstuvwxyz0123456789", ["g", "hp"].concat()),
            "aws AKIAABCDEFGHIJKLMNOP".to_string(),
            format!("{}\nMIIBOgIBAAJBAKj34GkxFhD90vcNLYLInFEX6Ppy1tPf9Cnzj4p4WGeKLs1Pt8Qu\n{}", pem("BEGIN"), pem("END")),
            "hex 0123456789abcdef0123456789abcdef".to_string(),
            "b64 QWxhZGRpbjpvcGVuIHNlc2FtZQ9xYmFzZTY0VGVzdA".to_string(),
            "password is hunter22".to_string(),
            "mail jane.doe@example.com".to_string(),
            "call +92 300 0000000 or 0300-0000000 or (555) 123-4567".to_string(),
            "card 4111 1111 1111 1111".to_string(),
            "iban GB82WEST12345698765432".to_string(),
            "account TRD-1234567 and 123456789".to_string(),
        ];
        let leaks = [
            "123456789012-abcdef", "sk-ant-", "_abcdefghijklmnop", "AKIAABCDEFGHIJKLMNOP", "MIIBOgIBAAJB", "0123456789abcdef0123", "QWxhZGRpbjpvcGVu",
            "hunter22", "jane.doe", "300 0000000", "0300-0000000", "123-4567", "4111 1111", "GB82WEST", "TRD-1234567", "123456789",
        ];
        let out = scrub(&raw.join("\n"));
        for l in leaks {
            assert!(!out.contains(l), "{l} survived:\n{out}");
        }
        // Ordinary words, dates, times and item ids stay.
        let keep = scrub("D12 ships 2026-12-28 at 10:30 for 3 teams, see PR 4.");
        assert_eq!(keep, "D12 ships 2026-12-28 at 10:30 for 3 teams, see PR 4.");
    }

    #[test]
    fn blocks_split_from_words() {
        let (rest, blocks) = split_blocks("<!-- marker -->hello <a x=\"1\">inner</a> world <b/> 3 < 4");
        assert_eq!(rest, "hello  world  3 < 4");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].0, "a");
        assert_eq!(blocks[0].2, "inner");
    }

    #[test]
    fn warning_text() {
        assert_eq!(warn_text(&json!({ "no_owner": [], "to_confirm": [] })), None);
        let t = warn_text(&json!({ "no_owner": ["D4"], "to_confirm": ["C7", "C8"] })).unwrap();
        assert!(t.contains("1 open item with no owner (D4)") && t.contains("2 decisions to confirm (C7, C8)"), "{t}");
    }
}
