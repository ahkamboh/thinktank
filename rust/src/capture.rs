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
use std::collections::HashMap;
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
/// Rules and decisions taken from one user message, at most.
const RULES_PER_TURN: usize = 2;
/// A rule, decision or relayed find this close to an earlier capture is the
/// same one said again: it merges into that capture.
pub const CAPTURE_DUP_SIM: f64 = 0.80;
/// Approvals of different questions can read alike ("merge PR 5" and "merge
/// PR 6"), so only near-identical ones merge.
pub const APPROVAL_DUP_SIM: f64 = 0.95;
/// How far back a scan reads for the question a reply answers.
const LOOK_BACK: u64 = 512 * 1024;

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
    approve: Regex,
    approve_start: Regex,
    decline: Regex,
    hedge: Regex,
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
        approve: Regex::new(r"(?i)^(yes|yep|yeah|ok|okay|sure|go|go ahead|go for it|do it|do that|approved?|ship it|sounds good|perfect|great|lgtm|please do|proceed|confirmed?)(?-u:\b)[\s,.!]*(do it|go ahead|please|thanks|go|ship it|proceed)?[\s.!]*$").expect("approve"),
        approve_start: Regex::new(r"(?i)^(yes|yep|yeah|ok|okay|sure|go ahead|go for it|do it|approved?|ship it|sounds good|lgtm|please do|proceed|confirmed?|let's do it|let's go)(?-u:\b)").expect("approve start"),
        decline: Regex::new(r"(?i)^(no|nope|don't|do not|not now|skip( it| that)?|drop (it|that)|cancel( it| that)?|leave it|never mind)(?-u:\b)").expect("decline"),
        hedge: Regex::new(r"(?i)(?-u:\b)(but|however|wait|hold on|hold off|not yet|don't|do not|instead|first check|before you)(?-u:\b)").expect("hedge"),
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
    /// The user's own words (typed, or spoken on a voice call), or the assistant's reply.
    Own,
    /// A message relayed from another session, with its sender.
    Peer(String),
    /// Text inside a voice call record.
    Voice,
    /// The assistant's explicit question (a wrap-up ask or AskUserQuestion),
    /// with the answers it offered as buttons.
    Ask(Vec<String>),
}

/// One turn of a transcript: `fresh` when it is new since the last scan
/// (older turns are read only as context for a reply).
#[derive(Debug, Clone)]
pub struct Ev {
    pub turn: Turn,
    pub src: Src,
    pub fresh: bool,
}

fn machine_words(t: &str) -> bool {
    t.starts_with("Caveat:")
        || t.starts_with("[Request interrupted")
        || t.starts_with("This session is being continued")
        || t.starts_with("Base directory for this skill")
        || t.starts_with("Stop hook feedback")
        || t.starts_with("Another Claude session sent a message")
}

fn turn_of(d: &Value, role: &str, text: String) -> Turn {
    Turn {
        role: role.into(),
        text,
        session: d["sessionId"].as_str().map(str::to_string),
        project: ingest::project_of(d["cwd"].as_str()),
        model: None,
        ts: ingest::parse_ts(&d["timestamp"]),
    }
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
    let (rest, blocks) = split_blocks(&raw);
    let mut out = Vec::new();
    let words = js::trim(&rest);
    let words = js::trim(p.voice_prefix.replace(words, "").as_ref()).to_string();
    if !words.is_empty() && !machine_words(&words) {
        out.push((turn_of(d, "user", words), Src::Own));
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
            out.push((turn_of(d, "peer", body), Src::Peer(from)));
        } else if p.voice_tag.is_match(&name) {
            out.push((turn_of(d, "voice", body), Src::Voice));
        }
    }
    out
}

/// The assistant's explicit questions in one line: a wrap-up `ask` with its
/// button labels, or AskUserQuestion's first question with its options.
fn asks_in(d: &Value) -> Vec<(Turn, Src)> {
    let mut out = Vec::new();
    for part in d["message"]["content"].as_array().into_iter().flatten() {
        if part["type"] != "tool_use" {
            continue;
        }
        let name = part["name"].as_str().unwrap_or("");
        let input = &part["input"];
        if name.ends_with("wrap_up") {
            if let Some(ask) = input["ask"].as_str().filter(|a| !js::trim(a).is_empty()) {
                let labels = input["actions"].as_array().into_iter().flatten().filter_map(|a| a["label"].as_str().map(str::to_string)).collect();
                out.push((turn_of(d, "assistant", js::trim(ask).to_string()), Src::Ask(labels)));
            }
        } else if name == "AskUserQuestion" {
            if let Some(q) = input["questions"].as_array().and_then(|qs| qs.first()) {
                if let Some(text) = q["question"].as_str() {
                    let labels = q["options"].as_array().into_iter().flatten().filter_map(|o| o["label"].as_str().map(str::to_string)).collect();
                    out.push((turn_of(d, "assistant", js::trim(text).to_string()), Src::Ask(labels)));
                }
            }
        }
    }
    out
}

/// Turns from transcript lines, each with where it came from and the byte
/// position of its line within `text`.
pub fn parse_lines(text: &str) -> Vec<(Turn, Src, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    for line in text.split_inclusive('\n') {
        let at = pos;
        pos += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        let Ok(d) = serde_json::from_str::<Value>(line) else { continue };
        if d["isSidechain"] == json!(true) {
            continue;
        }
        match d["type"].as_str() {
            Some("user") if d["isMeta"] == json!(true) => match d["origin"]["kind"].as_str() {
                // A teammate's message, relayed by the host: always peer.
                Some("peer") => {
                    let body = d["origin"]["body"].as_str().map(str::to_string).unwrap_or_default();
                    let body = js::trim(&split_blocks(&body).0).to_string();
                    let from = d["origin"]["name"].as_str().or(d["origin"]["from"].as_str()).unwrap_or("another session").to_string();
                    if !body.is_empty() {
                        out.push((turn_of(&d, "peer", body), Src::Peer(from), at));
                    }
                }
                // The user speaking on a voice call: their own words.
                Some("voice-call") => out.extend(user_line(&d).into_iter().map(|(t, s)| (t, s, at))),
                _ => {}
            },
            Some("user") => out.extend(user_line(&d).into_iter().map(|(t, s)| (t, s, at))),
            Some("assistant") => {
                let text: Vec<&str> = d["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| p["type"] == "text")
                    .filter_map(|p| p["text"].as_str())
                    .collect();
                if !text.is_empty() {
                    out.push((turn_of(&d, "assistant", text.join("\n")), Src::Own, at));
                } else if let Some(s) = d["message"]["content"].as_str() {
                    out.push((turn_of(&d, "assistant", s.to_string()), Src::Own, at));
                }
                out.extend(asks_in(&d).into_iter().map(|(t, s)| (t, s, at)));
            }
            // Codex rollout files.
            _ => {
                if let Some(t) = ingest::parse_line(line) {
                    out.push((t, Src::Own, at));
                }
            }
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

/// The user's reply to a question: Some(true) approves, Some(false) declines.
/// Buttons count as the label the user clicked.
fn verdict(words: &str, labels: &[String]) -> Option<bool> {
    let p = pats();
    let w = js::trim(words);
    if js::len16(w) > 200 {
        return None;
    }
    if p.decline.is_match(w) {
        return Some(false);
    }
    if p.approve.is_match(w) {
        return Some(true);
    }
    if let Some(l) = labels.iter().find(|l| js::trim(l).eq_ignore_ascii_case(w)) {
        return Some(!p.decline.is_match(js::trim(l)));
    }
    // "yes, and keep the old flag too": an approval with a little more said,
    // unless it hedges or asks something back.
    if p.approve_start.is_match(w) && js::len16(w) <= 160 && !w.ends_with('?') && !p.hedge.is_match(w) {
        return Some(true);
    }
    None
}

/// Everything in these turns worth confirming (before the "already saved"
/// check). Only fresh turns produce finds; older ones are context.
pub fn find_all(evs: &[Ev]) -> Vec<Found> {
    let p = pats();
    let mut out = Vec::new();
    let mut last_text: Option<String> = None;
    let mut last_ask: Option<(String, Vec<String>)> = None;
    for ev in evs {
        let t = &ev.turn;
        let found = |statement: String, quote: String, guess: &'static str, from: String| Found {
            statement,
            quote,
            guess,
            from,
            ts: t.ts,
            session: t.session.clone(),
            project: t.project.clone(),
        };
        match &ev.src {
            Src::Own if t.role == "assistant" => last_text = Some(t.text.clone()),
            Src::Ask(labels) => last_ask = Some((t.text.clone(), labels.clone())),
            Src::Own => {
                let safe = redact_secrets(&t.text).text;
                let labels = last_ask.as_ref().map(|a| a.1.clone()).unwrap_or_default();
                let proposal = last_ask.as_ref().map(|a| a.0.clone()).or_else(|| last_text.as_deref().and_then(|x| ingest::proposal_of(&redact_secrets(x).text)));
                match (verdict(&safe, &labels), proposal) {
                    (Some(approved), Some(prop)) => {
                        if ev.fresh {
                            let guess = if approved { "approval" } else { "decline" };
                            out.push(found(prop, js::trim(&safe).to_string(), guess, "user".into()));
                        }
                    }
                    (Some(_), None) => {}
                    (None, _) if ev.fresh => {
                        // The user's own rules and decisions: at most two a turn.
                        let mut n = 0;
                        for c in crate::extract::chat_candidates(&safe, None) {
                            if n >= RULES_PER_TURN || !DURABLE.contains(&c.kind.as_str()) || !p.rule.is_match(&c.text) {
                                continue;
                            }
                            let guess = if p.strong_rule.is_match(&c.text) { "rule" } else { "decision" };
                            out.push(found(c.text.clone(), c.text, guess, "user".into()));
                            n += 1;
                        }
                    }
                    _ => {}
                }
                last_text = None;
                last_ask = None;
            }
            Src::Peer(from) if ev.fresh => {
                for s in decision_sentences(&t.text) {
                    out.push(found(s.clone(), s, "peer", from.clone()));
                }
            }
            Src::Voice if ev.fresh => {
                for s in decision_sentences(&t.text) {
                    out.push(found(s.clone(), s, "voice-record", "voice call record".into()));
                }
            }
            _ => {}
        }
    }
    out
}

/// Kinds of memory candidate that can be a rule or a decision.
const DURABLE: [&str; 3] = ["decision", "constraint", "preference"];

/// Every kind of find.
pub const GUESSES: [&str; 6] = ["approval", "decline", "rule", "decision", "peer", "voice-record"];

/// How much a find can be trusted: high for the user's own yes or no to a
/// proposal, medium for rules and decisions picked out of their words and
/// for teammates' messages, low for voice call records.
pub fn confidence(guess: &str) -> &'static str {
    match guess {
        "approval" | "decline" => "high",
        "voice-record" => "low",
        _ => "medium",
    }
}

/// The kinds of find at a confidence level.
pub fn guesses_at(level: &str) -> Option<Vec<&'static str>> {
    match level {
        "high" | "medium" | "low" => Some(GUESSES.iter().copied().filter(|g| confidence(g) == level).collect()),
        _ => None,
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

/// The turns of a transcript to look at, and the offset to store. Turns
/// since the last scan are fresh; up to LOOK_BACK bytes before them are read
/// too, so a "yes" at the start of a turn finds the question that ended the
/// one before.
fn new_turns(path: &Path, prev: Option<u64>) -> std::io::Result<(Vec<Ev>, u64)> {
    let size = std::fs::metadata(path)?.len();
    let read = |from: u64, max: u64| -> std::io::Result<(String, u64, u64)> {
        // Start at a line boundary at or after `from`.
        let (mut text, end) = read_lines(path, from, max)?;
        let mut start = from;
        if from > 0 {
            match text.find('\n') {
                Some(i) => {
                    start += i as u64 + 1;
                    text = text[i + 1..].to_string();
                }
                None => text.clear(),
            }
        }
        Ok((text, start, end))
    };
    match prev {
        Some(off) if off <= size => {
            let from = off.saturating_sub(LOOK_BACK);
            let (text, start, end) = read(from, (off - from) + MAX_READ)?;
            let evs = parse_lines(&text)
                .into_iter()
                .map(|(turn, src, at)| Ev { fresh: start + at as u64 >= off, turn, src })
                .collect();
            Ok((evs, end))
        }
        // First sight (or the file was replaced): only the turn that just
        // ended is fresh (the user's messages since the assistant last spoke,
        // and what followed); that last assistant message is context.
        _ => {
            let (text, _, end) = read(size.saturating_sub(FIRST_WINDOW), FIRST_WINDOW + 1)?;
            let all = parse_lines(&text);
            let last_user = all.iter().rposition(|(t, s, _)| *s == Src::Own && t.role == "user");
            let first_fresh = match last_user {
                Some(u) => all[..u].iter().rposition(|(t, s, _)| t.role == "assistant" || matches!(s, Src::Ask(_))).map(|a| a + 1).unwrap_or(0),
                None => all.len(),
            };
            let evs = all.into_iter().enumerate().map(|(i, (turn, src, _))| Ev { fresh: i >= first_fresh, turn, src }).collect();
            Ok((evs, end))
        }
    }
}

/// The stored decision and the earlier capture closest to a vector:
/// (short id, status, cosine) for each.
type Near = Option<(String, String, f64)>;
fn nearest_items(conn: &Connection, v: &[f32]) -> Res<(Near, Near)> {
    let mut st = conn
        .prepare_cached("SELECT kind, num, status, embedding FROM items WHERE kind IN ('decision', 'capture') AND embedding IS NOT NULL")
        .map_err(e)?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Vec<u8>>(3)?)))
        .map_err(e)?;
    let (mut dec, mut cap): (Near, Near) = (None, None);
    for row in rows {
        let (kind, num, status, blob) = row.map_err(e)?;
        let c = items::cosine(v, &crate::embed::from_blob(&blob));
        let slot = if kind == "capture" { &mut cap } else { &mut dec };
        if slot.as_ref().is_none_or(|b| c > b.2) {
            *slot = Some((format!("{}{num}", if kind == "capture" { 'C' } else { 'D' }), status, c));
        }
    }
    Ok((dec, cap))
}

/// How close to an earlier capture a find of this kind may be before it
/// counts as the same one.
pub fn dup_sim(guess: &str) -> f64 {
    if matches!(guess, "approval" | "decline") { APPROVAL_DUP_SIM } else { CAPTURE_DUP_SIM }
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
    let dec = {
        let mut r = brain.reader();
        let (dec, cap) = nearest_items(&r.conn, &v)?;
        // Already a decision, or said before and queued (merged into that capture).
        if dec.as_ref().is_some_and(|d| d.2 >= SAVED_SIM) || cap.as_ref().is_some_and(|c| c.2 >= dup_sim(f.guess)) {
            return Ok(None);
        }
        if r.nearest_active(brain.primary(), &v)?.is_some_and(|(_, c)| c >= SAVED_SIM) {
            return Ok(None);
        }
        dec
    };
    let may_replace = dec.filter(|d| d.2 >= RELATED_SIM && !matches!(d.1.as_str(), "declined" | "superseded")).map(|d| d.0);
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

/// Re-score the to-confirm queue under the current rules: a capture that is
/// already a decision, or the same as an earlier capture, is dismissed, and at
/// most two rules or decisions stay from one turn. Only captures change, and
/// only to `dismissed` with a reason; nothing is deleted.
pub fn rescore(brain: &Brain, dry: bool) -> Res<Value> {
    type Row = (String, i64, Option<String>, i64, Option<String>, Vec<f32>);
    let load = |sql: &str| -> Res<Vec<Row>> {
        let r = brain.reader();
        let mut st = r.conn.prepare(sql).map_err(e)?;
        let rows = st
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, i64>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, Vec<u8>>(5)?))
            })
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(rows.into_iter().map(|(a, b, c, d, f, g)| (a, b, c, d, f, crate::embed::from_blob(&g))).collect())
    };
    let queue = load("SELECT id, num, session, created_at, detail, embedding FROM items WHERE kind = 'capture' AND status = 'to_confirm' AND embedding IS NOT NULL ORDER BY num")?;
    let decisions = load("SELECT id, num, session, created_at, detail, embedding FROM items WHERE kind = 'decision' AND embedding IS NOT NULL")?;
    let settled = load("SELECT id, num, session, created_at, detail, embedding FROM items WHERE kind = 'capture' AND status != 'to_confirm' AND embedding IS NOT NULL")?;
    let mut kept: Vec<(i64, &Vec<f32>)> = Vec::new();
    let mut per_turn: HashMap<(Option<String>, i64), usize> = HashMap::new();
    let mut out: Vec<(String, String)> = Vec::new();
    let (mut as_decision, mut as_dup, mut over_turn) = (0, 0, 0);
    for (id, _, session, at, guess, v) in &queue {
        let g = guess.as_deref().unwrap_or("rule");
        if let Some(d) = decisions.iter().find(|d| items::cosine(v, &d.5) >= SAVED_SIM) {
            out.push((id.clone(), format!("already decision D{} (rescore)", d.1)));
            as_decision += 1;
            continue;
        }
        let earlier = kept.iter().map(|(n, w)| (*n, *w)).chain(settled.iter().map(|x| (x.1, &x.5))).find(|(_, w)| items::cosine(v, w) >= dup_sim(g));
        if let Some((n, _)) = earlier {
            out.push((id.clone(), format!("same as C{n} (rescore)")));
            as_dup += 1;
            continue;
        }
        if matches!(g, "rule" | "decision") {
            let k = per_turn.entry((session.clone(), *at)).or_default();
            if *k >= RULES_PER_TURN {
                out.push((id.clone(), "more than two rules from one message (rescore)".into()));
                over_turn += 1;
                continue;
            }
            *k += 1;
        }
        let num = queue.iter().find(|q| q.0 == *id).map(|q| q.1).unwrap_or(0);
        kept.push((num, v));
    }
    if !dry && !out.is_empty() {
        let who = Ident { agent: Some("thinktank-capture".into()), app: Some("thinktank".into()), ..Default::default() };
        brain.store().tx(|s| {
            for (id, reason) in &out {
                if let Some(it) = items::find(&s.conn, id)? {
                    let c = items::Change { status: Some("dismissed".into()), reason: Some(reason.clone()), ..Default::default() };
                    items::apply(&s.conn, &who, &it, &c, None)?;
                }
            }
            Ok(())
        })?;
    }
    Ok(json!({
        "dry_run": dry, "to_confirm_before": queue.len(), "to_confirm_after": queue.len() - out.len(),
        "dismissed": { "already_a_decision": as_decision, "same_as_earlier": as_dup, "over_two_per_message": over_turn },
    }))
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

    /// Every turn fresh, as one scan of new lines.
    fn evs(text: &str) -> Vec<Ev> {
        parse_lines(text).into_iter().map(|(turn, src, _)| Ev { turn, src, fresh: true }).collect()
    }

    fn ask(question: &str, labels: &[&str]) -> String {
        let actions: Vec<Value> = labels.iter().map(|l| json!({ "label": l })).collect();
        cc("assistant", json!([{ "type": "tool_use", "name": "mcp__ccd_turn__wrap_up", "input": { "ask": question, "actions": actions, "recap": "Tests pass." } }]), "2026-01-02T10:00:00.000Z")
    }

    fn meta(origin: Value, text: &str) -> String {
        json!({ "type": "user", "isMeta": true, "origin": origin, "sessionId": "s1", "cwd": "/w/demo", "timestamp": "2026-01-02T10:00:05.000Z",
                "message": { "role": "user", "content": text } }).to_string()
    }

    fn guesses(text: &str) -> Vec<&'static str> {
        find_all(&evs(text)).iter().map(|f| f.guess).collect()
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
        let turns = evs(&lines);
        assert_eq!(turns.iter().filter(|e| matches!(e.src, Src::Peer(_))).count(), 1);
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
        let f = find_all(&evs(&voice_line));
        assert_eq!(f.iter().map(|x| x.guess).collect::<Vec<_>>(), vec!["approval"], "{f:#?}");
        // A relayed "yes" never approves.
        let relayed = [ask.clone(), txt("user", "<cross-session-message from-name=\"ops\">yes go ahead</cross-session-message>", "2026-01-02T10:00:05.000Z")].join("\n");
        assert!(find_all(&evs(&relayed)).is_empty());
        // Background blocks and tool results are never a source.
        let background = [
            ask.clone(),
            txt("user", "<system-reminder>From now on, never deploy on Fridays.</system-reminder>", "2026-01-02T10:00:05.000Z"),
            txt("user", "<task-notification>yes go ahead</task-notification>", "2026-01-02T10:00:06.000Z"),
            cc("user", json!([{ "type": "tool_result", "content": "From now on, never deploy on Fridays." }]), "2026-01-02T10:00:07.000Z"),
            cc("user", json!([{ "type": "text", "text": "From now on, always run the tests." }, { "type": "tool_result", "content": "x" }]), "2026-01-02T10:00:08.000Z"),
        ]
        .join("\n");
        assert!(find_all(&evs(&background)).is_empty(), "{:#?}", find_all(&evs(&background)));
        // A voice call record is low confidence, never an approval.
        let record = [ask, txt("user", "<VoiceCallRecord>yes go ahead. We decided the pricing page ships on Monday.</VoiceCallRecord>", "2026-01-02T10:00:05.000Z")].join("\n");
        let f = find_all(&evs(&record));
        assert_eq!(f.iter().map(|x| x.guess).collect::<Vec<_>>(), vec!["voice-record"], "{f:#?}");
        assert_eq!(confidence(f[0].guess), "low");
        assert_eq!(guesses_at("high").unwrap(), vec!["approval", "decline"]);
        assert_eq!(guesses_at("medium").unwrap(), vec!["rule", "decision", "peer"]);
        assert!(guesses_at("sure").is_none());
        assert!(f[0].statement.contains("pricing page"));
    }

    #[test]
    fn host_relayed_messages_and_voice_calls() {
        // How the host records a teammate's message: a meta line with origin peer.
        let peer = meta(json!({ "kind": "peer", "name": "release team", "from": "local_x", "body": "Status: done.\nDecided: we ship the CSV export on Monday." }), "Another Claude session sent a message: ...");
        let f = find_all(&evs(&peer));
        assert_eq!(f.iter().map(|x| (x.guess, x.from.as_str())).collect::<Vec<_>>(), vec![("peer", "release team")], "{f:#?}");
        // The user speaking on a voice call: their own words, so it can approve.
        let voice = [ask("Merge PR 6 now?", &["Merge it", "Not now"]), meta(json!({ "kind": "voice-call", "saidAt": "x" }), "Spoken on a voice call: yes go ahead")].join("\n");
        let f = find_all(&evs(&voice));
        assert_eq!(f.iter().map(|x| x.guess).collect::<Vec<_>>(), vec!["approval"], "{f:#?}");
        assert_eq!(f[0].statement, "Merge PR 6 now?");
        // Other meta lines (system notes) say nothing.
        assert!(guesses(&meta(json!({ "kind": "other" }), "From now on, never deploy on Fridays.")).is_empty());
    }

    #[test]
    fn asks_buttons_and_looser_yes() {
        let q = ask("Install the hooks on this Mac?", &["Install them", "Not now"]);
        assert_eq!(guesses(&[q.clone(), txt("user", "Install them", "2026-01-02T10:00:05.000Z")].join("\n")), vec!["approval"]);
        assert_eq!(guesses(&[q.clone(), txt("user", "Not now", "2026-01-02T10:00:05.000Z")].join("\n")), vec!["decline"]);
        assert_eq!(guesses(&[q.clone(), txt("user", "yes, and keep the old flag too", "2026-01-02T10:00:05.000Z")].join("\n")), vec!["approval"]);
        assert!(guesses(&[q.clone(), txt("user", "yes but wait for CI first", "2026-01-02T10:00:05.000Z")].join("\n")).is_empty());
        assert!(guesses(&[q, txt("user", "yes?", "2026-01-02T10:00:05.000Z")].join("\n")).is_empty());
    }

    #[test]
    fn a_reply_finds_the_question_from_the_scan_before() {
        let text = [ask("Turn on the daily report?", &[]), txt("user", "go ahead", "2026-01-02T10:00:05.000Z")].join("\n");
        let mut e = evs(&text);
        e[0].fresh = false; // the question was in the last scan
        assert_eq!(find_all(&e).iter().map(|f| f.guess).collect::<Vec<_>>(), vec!["approval"]);
        let mut e = evs(&text);
        e[1].fresh = false; // the reply was already scanned
        assert!(find_all(&e).is_empty());
    }

    #[test]
    fn at_most_two_rules_a_message() {
        let msg = "From now on, never deploy on Fridays. Always run the tests first. Never paste keys into chat. From now on, every release gets a changelog.";
        assert_eq!(guesses(&txt("user", msg, "2026-01-02T10:00:05.000Z")).len(), 2);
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
