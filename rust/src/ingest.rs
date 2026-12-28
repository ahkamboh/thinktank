//! Opt-in local transcript ingest (v2's replacement for the browser
//! extension): reads Claude Code (`~/.claude/projects/**/*.jsonl`) and Codex
//! (`~/.codex/sessions/**/*.jsonl`) session logs from where it stopped last
//! time, redacts secrets, and keeps only what is durable:
//!
//! - the user's own decisions, constraints and preferences become memories
//!   (chat-mode extraction, dedupe and supersede as for any save);
//! - a short "yes, do it" or "no, because ..." right after the assistant
//!   proposed something records that proposal as approved or declined in the
//!   decision tracker, with the user's words as the reason.
//!
//! Tool output, sub-agent prompts, system text and messages from other
//! sessions are skipped. Cursor's history is a binary database and is not
//! read.

use crate::daemon::Paths;
use crate::extract::{chat_candidates, Candidate};
use crate::js::{self, now_ms};
use crate::ledger::{self, Ident};
use crate::redact::redact_secrets;
use crate::store::Event;
use crate::tools::{self, Brain};
use regex::Regex;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// One user or assistant turn pulled from a transcript line.
#[derive(Debug, Clone)]
pub struct Turn {
    pub role: String,
    pub text: String,
    pub session: Option<String>,
    pub project: Option<String>,
    pub model: Option<String>,
    pub ts: i64,
}

fn text_parts(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let mut out = Vec::new();
            for p in parts {
                let t = p["type"].as_str().unwrap_or("");
                if matches!(t, "text" | "input_text" | "output_text") {
                    if let Some(s) = p["text"].as_str() {
                        out.push(s.to_string());
                    }
                } else if matches!(t, "tool_result" | "tool_use" | "function_call" | "function_call_output") {
                    return None;
                }
            }
            (!out.is_empty()).then(|| out.join("\n"))
        }
        _ => None,
    }
}

/// Drop leading `<!-- ... -->` markers some apps put before the user's words.
fn strip_marker_comments(t: &str) -> &str {
    let mut s = js::trim(t);
    while let Some(rest) = s.strip_prefix("<!--") {
        match rest.find("-->") {
            Some(end) => s = js::trim(&rest[end + 3..]),
            None => break,
        }
    }
    s
}

/// Text that is not the user speaking (commands, system notes, relayed
/// messages from other sessions).
fn is_machine_text(t: &str) -> bool {
    let s = strip_marker_comments(t);
    s.is_empty()
        || s.starts_with('<')
        || s.starts_with("Caveat:")
        || s.starts_with("[Request interrupted")
        || s.starts_with("This session is being continued")
        || s.starts_with("Base directory for this skill")
}

pub fn project_of(cwd: Option<&str>) -> Option<String> {
    let p = Path::new(cwd?);
    let mut name = p.file_name()?.to_string_lossy().into_owned();
    // A worktree folder maps to its repo: .../<repo>/.worktrees/<name>.
    let comps: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    if let Some(i) = comps.iter().position(|c| c == ".worktrees" || c == "worktrees") {
        if i > 0 {
            name = comps[i - 1].clone();
        }
    }
    Some(name)
}

pub fn parse_ts(v: &Value) -> i64 {
    // ISO-8601 "2026-12-27T11:02:03.123Z" without a date crate.
    let Some(s) = v.as_str() else { return now_ms() };
    let num = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) =
        (num(0, 4), num(5, 7), num(8, 10), num(11, 13), num(14, 16), num(17, 19))
    else {
        return now_ms();
    };
    let ms = s.get(20..23).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    ((days * 86_400 + h * 3600 + mi * 60 + se) * 1000) + ms
}

/// Parse one JSONL line from Claude Code or Codex into a turn, if it is a
/// real user or assistant message.
pub fn parse_line(line: &str) -> Option<Turn> {
    let d: Value = serde_json::from_str(line).ok()?;
    // Claude Code
    if let Some(t) = d["type"].as_str().filter(|t| *t == "user" || *t == "assistant") {
        if d["isMeta"] == json!(true) || d["isSidechain"] == json!(true) {
            return None;
        }
        let msg = &d["message"];
        let raw = text_parts(&msg["content"])?;
        if t == "user" && is_machine_text(&raw) {
            return None;
        }
        let text = if t == "user" { strip_marker_comments(&raw).to_string() } else { raw };
        return Some(Turn {
            role: t.to_string(),
            text,
            session: d["sessionId"].as_str().map(str::to_string),
            project: project_of(d["cwd"].as_str()),
            model: msg["model"].as_str().map(str::to_string),
            ts: parse_ts(&d["timestamp"]),
        });
    }
    // Codex rollout files
    if d["type"] == "response_item" && d["payload"]["type"] == "message" {
        let role = d["payload"]["role"].as_str()?;
        if role != "user" && role != "assistant" {
            return None;
        }
        let text = text_parts(&d["payload"]["content"])?;
        if role == "user" && is_machine_text(&text) {
            return None;
        }
        return Some(Turn {
            role: role.into(),
            text,
            session: None,
            project: None,
            model: None,
            ts: parse_ts(&d["timestamp"]),
        });
    }
    None
}

struct Pats {
    approve: Regex,
    decline: Regex,
    proposal: Regex,
}

fn pats() -> &'static Pats {
    static P: OnceLock<Pats> = OnceLock::new();
    P.get_or_init(|| Pats {
        approve: Regex::new(r"(?i)^(yes|yep|yeah|ok|okay|sure|go|go ahead|go for it|do it|do that|approved?|ship it|sounds good|perfect|great|lgtm|please do|proceed|confirmed?)(?-u:\b)[\s,.!]*(do it|go ahead|please|thanks|go|ship it|proceed)?[\s.!]*$").expect("approve"),
        decline: Regex::new(r"(?i)^(no|nope|don't|do not|not now|skip( it| that)?|drop (it|that)|cancel( it| that)?|leave it|never mind)(?-u:\b)").expect("decline"),
        proposal: Regex::new(r"(?i)(want me to|should i|shall i|do you want|would you like me to|i (can|could|suggest|recommend|propose)|my (pick|recommendation)|i'd (suggest|recommend)|ready to)").expect("proposal"),
    })
}

/// The assistant's proposal in its last message: the last sentence that
/// proposes or asks for a go-ahead.
pub fn proposal_of(text: &str) -> Option<String> {
    let p = pats();
    let tail: Vec<String> = text
        .lines()
        .rev()
        .filter(|l| !js::trim(l).is_empty())
        .take(6)
        .map(str::to_string)
        .collect();
    for l in tail {
        for s in crate::extract::split_sentences(&l).into_iter().rev() {
            if p.proposal.is_match(&s) && js::len16(&s) >= 12 {
                let plain = s.replace("**", "").replace("__", "").replace('`', "");
                return Some(crate::format::clip(&plain, 240));
            }
        }
    }
    None
}

/// What ingest would do with a run of turns.
#[derive(Debug, Default)]
pub struct Plan {
    pub memories: Vec<(Turn, Vec<Candidate>)>,
    /// (proposal, approved?, user words, turn)
    pub decisions: Vec<(String, bool, String, Turn)>,
}

const DURABLE_KINDS: [&str; 3] = ["decision", "constraint", "preference"];

pub fn plan(turns: &[Turn]) -> Plan {
    let p = pats();
    let mut out = Plan::default();
    let mut last_assistant: Option<&Turn> = None;
    for t in turns {
        if t.role == "assistant" {
            last_assistant = Some(t);
            continue;
        }
        let safe = redact_secrets(&t.text).text;
        let short = js::len16(js::trim(&safe)) <= 200;
        if short {
            if let Some(prev) = last_assistant {
                let approve = p.approve.is_match(js::trim(&safe));
                let decline = !approve && p.decline.is_match(js::trim(&safe));
                if approve || decline {
                    if let Some(prop) = proposal_of(&redact_secrets(&prev.text).text) {
                        out.decisions.push((prop, approve, js::trim(&safe).to_string(), t.clone()));
                    }
                    last_assistant = None;
                    continue;
                }
            }
        }
        let cands: Vec<Candidate> = chat_candidates(&safe, None)
            .into_iter()
            .filter(|c| DURABLE_KINDS.contains(&c.kind.as_str()))
            .collect();
        if !cands.is_empty() {
            out.memories.push((t.clone(), cands));
        }
        last_assistant = None;
    }
    out
}

/// Read complete lines of `path` from byte `offset`; returns the turns and
/// the new offset (just past the last complete line).
fn read_from(path: &Path, offset: u64) -> std::io::Result<(Vec<Turn>, u64, usize)> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let start = if offset > len { 0 } else { offset };
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(64 * 1024 * 1024).read_to_end(&mut buf)?;
    let end = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..end]);
    let mut turns = Vec::new();
    let mut lines = 0;
    for line in text.lines() {
        lines += 1;
        if let Some(t) = parse_line(line) {
            turns.push(t);
        }
    }
    Ok((turns, start + end as u64, lines))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

pub fn default_roots() -> Vec<(PathBuf, &'static str)> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    let mut roots = vec![(home.join(".claude").join("projects"), "claude-code"), (home.join(".codex").join("sessions"), "codex")];
    if let Ok(extra) = std::env::var("THINKTANK_INGEST_ROOTS") {
        for r in std::env::split_paths(&extra) {
            roots.push((r, "claude-code"));
        }
    }
    roots
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Report {
    pub files: usize,
    pub lines: usize,
    pub turns: usize,
    pub memories_saved: usize,
    pub memories_merged: usize,
    pub approvals: usize,
    pub declines: usize,
}

/// Apply ingest to the brain for a set of files (incremental by offset).
pub fn run(brain: &Brain, files: &[(PathBuf, &str)], project_override: Option<&str>, limit: usize) -> Result<Report, String> {
    let mut rep = Report::default();
    for (path, source) in files.iter().take(limit) {
        let key = path.display().to_string();
        let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
        let size = meta.len() as i64;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let prev: Option<(i64, i64)> = brain
            .store()
            .conn
            .query_row("SELECT offset, size FROM ingest_files WHERE path = ?", [&key], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok();
        if prev.is_some_and(|(off, sz)| sz == size && off >= size) {
            continue;
        }
        let offset = prev.map(|p| p.0).unwrap_or(0) as u64;
        let (turns, new_off, lines) = read_from(path, offset).map_err(|e| e.to_string())?;
        rep.files += 1;
        rep.lines += lines;
        rep.turns += turns.len();
        let pl = plan(&turns);
        let mut saved = 0usize;
        for (turn, cands) in &pl.memories {
            let ev = Event {
                source: source.to_string(),
                tool: Some(format!("{source}-transcript")),
                model: None,
                ts: turn.ts,
                project: project_override.map(str::to_string).or(turn.project.clone()),
                role: Some("user".into()),
            };
            let who = Ident { agent: Some(source.to_string()), app: Some("thinktank ingest".into()), session: turn.session.clone(), ..Default::default() };
            for o in tools::ingest(brain, &ev, cands, &who)? {
                match o {
                    crate::store::Outcome::Deduped(_) => rep.memories_merged += 1,
                    _ => {
                        rep.memories_saved += 1;
                        saved += 1;
                    }
                }
            }
        }
        for (prop, approved, words, turn) in &pl.decisions {
            let who = Ident { agent: Some(source.to_string()), app: Some("thinktank ingest".into()), session: turn.session.clone(), ..Default::default() };
            let idem = format!("ingest:{key}:{}:{}", turn.ts, approved);
            let mut args = json!({
                "title": prop,
                "status": if *approved { "approved" } else { "declined" },
                "decided_by": "user",
                "source": format!("{}#{}", key, turn.ts),
                "idempotency_key": idem,
            });
            if let Some(p) = project_override.map(str::to_string).or(turn.project.clone()) {
                args["project"] = json!(p);
            }
            if !approved {
                args["reason"] = json!(words);
            }
            crate::items::decision_suggest(brain, &who, &args)?;
            if *approved {
                rep.approvals += 1;
            } else {
                rep.declines += 1;
            }
        }
        let s = brain.store();
        s.conn
            .execute(
                "INSERT INTO ingest_files (path, source, size, mtime, offset, lines, saved, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(path) DO UPDATE SET size = excluded.size, mtime = excluded.mtime, offset = excluded.offset,
                   lines = lines + excluded.lines, saved = saved + excluded.saved, updated_at = excluded.updated_at",
                rusqlite::params![key, source, size, mtime, new_off as i64, lines as i64, saved as i64, now_ms()],
            )
            .map_err(|e| e.to_string())?;
        ledger::append(
            &s.conn,
            "ingest.file",
            None,
            Some(&format!("f:{key}")),
            &Ident { agent: Some("thinktank-ingest".into()), ..Default::default() },
            None,
            &json!({ "from": offset, "to": new_off, "turns": turns.len(), "saved": saved }),
        )?;
    }
    Ok(rep)
}

/// Every transcript file under the default roots.
pub fn discover() -> Vec<(PathBuf, &'static str)> {
    let mut files = Vec::new();
    for (root, source) in default_roots() {
        let mut found = Vec::new();
        walk(&root, &mut found);
        files.extend(found.into_iter().map(|p| (p, source)));
    }
    files
}

pub fn run_cli(paths: &Paths, args: &[String]) -> i32 {
    let get = |f: &str| args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).cloned();
    let dry = args.iter().any(|a| a == "--dry-run");
    let limit: usize = get("--limit").and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
    let project = get("--project");
    let files: Vec<(PathBuf, &str)> = match get("--file") {
        Some(f) => vec![(PathBuf::from(f), "claude-code")],
        None => discover(),
    };
    if dry {
        // Nothing is written: show what would be kept (already redacted).
        let mut total = Report::default();
        for (path, _) in files.iter().take(limit) {
            let Ok((turns, _, lines)) = read_from(path, 0) else { continue };
            total.files += 1;
            total.lines += lines;
            total.turns += turns.len();
            let pl = plan(&turns);
            for (t, cands) in &pl.memories {
                for c in cands {
                    println!("memory [{}] {} :: {}", c.kind, t.project.as_deref().unwrap_or("-"), c.text.replace('\n', " "));
                }
                total.memories_saved += cands.len();
            }
            for (prop, ok, words, _) in &pl.decisions {
                println!("decision [{}] {} :: user said: {}", if *ok { "approved" } else { "declined" }, prop, words);
                if *ok {
                    total.approvals += 1;
                } else {
                    total.declines += 1;
                }
            }
        }
        println!("{}", serde_json::to_string(&total).unwrap_or_default());
        return 0;
    }
    let brain = match crate::daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match run(&brain, &files, project.as_deref(), limit) {
        Ok(r) => {
            println!("{}", serde_json::to_string(&r).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("ingest failed: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(v: Value) -> String {
        v.to_string()
    }

    #[test]
    fn parses_and_skips() {
        let u = line(json!({"type":"user","message":{"role":"user","content":"We decided to use pnpm, never npm."},"sessionId":"s1","cwd":"/x/thinktank","timestamp":"2026-12-27T10:00:00.000Z"}));
        let t = parse_line(&u).unwrap();
        assert_eq!(t.project.as_deref(), Some("thinktank"));
        assert_eq!(t.ts, 1_798_365_600_000);
        let tool = line(json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"x"}]}}));
        assert!(parse_line(&tool).is_none());
        let meta = line(json!({"type":"user","isMeta":true,"message":{"role":"user","content":"hi"}}));
        assert!(parse_line(&meta).is_none());
        let relay = line(json!({"type":"user","message":{"role":"user","content":"<cross-session-message from=\"x\">do it</cross-session-message>"}}));
        assert!(parse_line(&relay).is_none());
        let marked = line(json!({"type":"user","message":{"role":"user","content":"<!-- attach -->\nWe must never ship on Fridays."}}));
        assert_eq!(parse_line(&marked).unwrap().text, "We must never ship on Fridays.");
        let wt = project_of(Some("/Users/a/GitHub/thinktank/.worktrees/rust-v2"));
        assert_eq!(wt.as_deref(), Some("thinktank"));
    }

    #[test]
    fn approvals_and_declines() {
        let mk = |role: &str, text: &str| Turn { role: role.into(), text: text.into(), session: None, project: None, model: None, ts: 0 };
        let turns = vec![
            mk("assistant", "The fix is ready.\nWant me to open the PR now?"),
            mk("user", "yes do it"),
            mk("assistant", "I could also add a dark mode toggle to the settings page."),
            mk("user", "no, dark mode can wait until next quarter"),
            mk("user", "We must never ship on Fridays."),
            mk("user", "my key is sk-ant-REDACTEDREDACTEDREDACTED1 and we decided to rotate it"),
        ];
        let p = plan(&turns);
        assert_eq!(p.decisions.len(), 2);
        assert!(p.decisions[0].1);
        assert!(p.decisions[0].0.contains("open the PR"));
        assert!(!p.decisions[1].1);
        assert!(p.decisions[1].2.contains("next quarter"));
        let texts: Vec<String> = p.memories.iter().flat_map(|(_, c)| c.iter().map(|c| c.text.clone())).collect();
        assert!(texts.iter().any(|t| t.contains("never ship on Fridays")));
        assert!(texts.iter().all(|t| !t.contains("sk-ant-")));
    }
}
