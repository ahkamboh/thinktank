//! `thinktank hook <event>`: Claude Code hooks so agents never forget to use
//! thinktank (see rust/HOOKS.md). Each reads the hook's JSON from stdin and
//! prints what Claude Code should see. Hooks fail open: any error prints
//! nothing and exits 0, so a hook can never block a session.

use crate::daemon::{Client, Paths};
use crate::js::estimate_tokens;
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;

/// Default token budget for what SessionStart injects.
pub const SESSION_START_BUDGET: i64 = 500;
/// Reminder at most this often per session on Stop.
const STOP_EVERY_MS: i64 = 30 * 60_000;
/// No reminder if the session wrote to thinktank this recently.
const RECENT_WRITE_MS: i64 = 15 * 60_000;

fn budget() -> i64 {
    std::env::var("THINKTANK_HOOK_BUDGET").ok().and_then(|v| v.parse().ok()).unwrap_or(SESSION_START_BUDGET).clamp(100, 4000)
}

fn read_input() -> Value {
    let mut s = String::new();
    let _ = std::io::stdin().take(1 << 20).read_to_string(&mut s);
    serde_json::from_str(&s).unwrap_or(Value::Null)
}

/// The project for a hook: the cwd's folder name, worktrees mapped to their repo.
pub fn project_for(input: &Value) -> Option<String> {
    let cwd = input["cwd"]
        .as_str()
        .map(str::to_string)
        .or_else(|| std::env::var("CLAUDE_PROJECT_DIR").ok())
        .or_else(|| std::env::current_dir().ok().map(|p| p.display().to_string()))?;
    crate::ingest::project_of(Some(&cwd))
}

/// Cut text to a token budget on a line boundary.
pub fn fit(text: &str, budget: i64) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let next = if out.is_empty() { line.to_string() } else { format!("{out}\n{line}") };
        if estimate_tokens(&next) as i64 > budget {
            break;
        }
        out = next;
    }
    out
}

fn marker(paths: &Paths, session: &str, kind: &str) -> PathBuf {
    let safe: String = session.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    paths.dir.join("hooks").join(format!("{safe}.{kind}"))
}

fn session_of(input: &Value) -> String {
    std::env::var("CLAUDE_CODE_HOST_SESSION_ID")
        .ok()
        .or_else(|| input["session_id"].as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

fn client(paths: &Paths) -> Client {
    let c = Client::new(paths.clone());
    c.set_ident(crate::mcp::identify(&json!({ "name": "claude-code", "version": "hook" })));
    c
}

/// The SessionStart context: the project's resume within the budget.
pub fn session_start_text(paths: &Paths, input: &Value, budget: i64) -> Option<String> {
    let project = project_for(input);
    let c = client(paths);
    let mut args = json!({ "tokenBudget": (budget - 40).max(60) });
    if let Some(p) = &project {
        args["project"] = json!(p);
    }
    let resume = c.call("memory_resume", &args).ok()?;
    let head = "thinktank (shared memory): context for this session. Save new decisions, approvals, asks and progress with the thinktank tools as you work.";
    Some(fit(&format!("{head}\n{resume}"), budget))
}

pub fn run(paths: &Paths, args: &[String]) -> i32 {
    let event = args.first().map(String::as_str).unwrap_or("");
    let input = read_input();
    let out: Option<Value> = match event {
        "session-start" => session_start_text(paths, &input, budget()).map(|t| {
            json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": t } })
        }),
        "prompt" => {
            // Only the first prompt of a session gets project context.
            let session = session_of(&input);
            let m = marker(paths, &session, "prompted");
            if m.exists() {
                None
            } else {
                let _ = std::fs::create_dir_all(m.parent().unwrap_or(&paths.dir));
                let _ = std::fs::write(&m, b"");
                let project = project_for(&input);
                let c = client(paths);
                let mut a = json!({ "limit": 8 });
                if let Some(p) = &project {
                    a["project"] = json!(p);
                }
                c.call("item_list", &a).ok().filter(|t| !t.starts_with("No ")).map(|t| {
                    json!({ "hookSpecificOutput": { "hookEventName": "UserPromptSubmit",
                        "additionalContext": fit(&format!("thinktank: open items for this project:\n{t}"), 250) } })
                })
            }
        }
        "pre-compact" => Some(json!({
            "systemMessage": "thinktank: before this context is compacted, new decisions, approvals, asks and progress should be saved (memory_save, decision_set_status, item_update). The resume comes back after compaction."
        })),
        "stop" => {
            if input["stop_hook_active"] == json!(true) {
                None
            } else {
                let session = session_of(&input);
                let m = marker(paths, &session, "stop");
                let now = crate::js::now_ms();
                let last = std::fs::metadata(&m)
                    .and_then(|x| x.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let wrote_recently = client(paths)
                    .raw(&json!({ "op": "session_writes", "session": session, "since": now - RECENT_WRITE_MS }))
                    .ok()
                    .and_then(|v| v["count"].as_i64())
                    .is_some_and(|n| n > 0);
                if now - last < STOP_EVERY_MS || wrote_recently {
                    None
                } else {
                    let _ = std::fs::create_dir_all(m.parent().unwrap_or(&paths.dir));
                    let _ = std::fs::write(&m, b"");
                    Some(json!({
                        "decision": "block",
                        "reason": "thinktank reminder (once): if this session made or changed a decision, approval, ask, status, progress or ETA, record it now with memory_save, decision_set_status, item_update or brain_post. If nothing changed, just stop."
                    }))
                }
            }
        }
        _ => {
            eprintln!("usage: thinktank hook session-start|prompt|pre-compact|stop  (reads the hook JSON on stdin)");
            return 0;
        }
    };
    if let Some(v) = out {
        println!("{v}");
    }
    0
}

/// The hook entries `setup --hooks` writes into Claude Code's settings.
pub fn hook_entries(exe: &str, with_prompt: bool) -> Vec<(&'static str, Value)> {
    let cmd = |ev: &str| json!([{ "hooks": [{ "type": "command", "command": format!("{exe} hook {ev}"), "timeout": 15 }] }]);
    let mut v = vec![("SessionStart", cmd("session-start")), ("PreCompact", cmd("pre-compact")), ("Stop", cmd("stop"))];
    if with_prompt {
        v.push(("UserPromptSubmit", cmd("prompt")));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_budget() {
        let text = (0..200).map(|i| format!("- [fact] line number {i} with some words in it")).collect::<Vec<_>>().join("\n");
        let out = fit(&text, 120);
        assert!(estimate_tokens(&out) as i64 <= 120);
        assert!(out.lines().count() > 3);
    }

    #[test]
    fn project_from_worktree() {
        let p = project_for(&json!({ "cwd": "/Users/x/GitHub/thinktank/.worktrees/rust-v2/rust" }));
        assert_eq!(p.as_deref(), Some("thinktank"));
        let p = project_for(&json!({ "cwd": "/Users/x/GitHub/thinktank/.worktrees/rust-v2" }));
        assert_eq!(p.as_deref(), Some("thinktank"));
    }
}
