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
/// The Stop hook waits at most this long for the daemon.
const STOP_WAIT_MS: u64 = 150;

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

/// Stop: hand the turn's transcript to the daemon for auto-capture and, if
/// this session leaves items with no owner or captures to confirm, warn the
/// user once per change. Never blocks, never starts a daemon.
fn stop(paths: &Paths, input: &Value) -> Option<Value> {
    let session = session_of(input);
    let msg = json!({
        "op": "capture",
        "path": input["transcript_path"],
        "session": session,
        "transcript_session": input["session_id"],
        "project": project_for(input),
    });
    let v = crate::daemon::request_quick(paths, &msg, STOP_WAIT_MS).ok()?;
    if v["ok"] != json!(true) || v["enabled"] != json!(true) {
        return None;
    }
    let m = marker(paths, &session, "warned");
    let Some(text) = crate::capture::warn_text(&v["warn"]) else {
        let _ = std::fs::remove_file(&m);
        return None;
    };
    if std::fs::read_to_string(&m).ok().as_deref() == Some(text.as_str()) {
        return None;
    }
    let _ = std::fs::create_dir_all(m.parent().unwrap_or(&paths.dir));
    let _ = std::fs::write(&m, &text);
    Some(json!({ "systemMessage": text }))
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
        "stop" => stop(paths, &input),
        "step" => {
            step(paths, &input);
            None
        }
        _ => {
            eprintln!("usage: thinktank hook session-start|prompt|pre-compact|stop|step  (reads the hook JSON on stdin)");
            return 0;
        }
    };
    if let Some(v) = out {
        println!("{v}");
    }
    0
}

/// The hook entries `setup --hooks` writes into Claude Code's settings.
pub fn hook_entries(exe: &str, with_prompt: bool, with_steps: bool) -> Vec<(&'static str, Value)> {
    let cmd = |ev: &str| json!([{ "hooks": [{ "type": "command", "command": format!("{exe} hook {ev}"), "timeout": 15 }] }]);
    let mut v = vec![("SessionStart", cmd("session-start")), ("PreCompact", cmd("pre-compact")), ("Stop", cmd("stop"))];
    if with_prompt {
        v.push(("UserPromptSubmit", cmd("prompt")));
    }
    if with_steps {
        v.push(("PostToolUse", json!([{ "matcher": "*", "hooks": [{ "type": "command", "command": format!("{exe} hook step"), "timeout": 5 }] }])));
    }
    v
}

/// The step hook waits at most this long for the daemon, then gives up.
const STEP_WAIT_MS: u64 = 50;

/// A uuid-like MCP server name (a connector id) says nothing to a person.
fn opaque(server: &str) -> bool {
    server.len() >= 32 && server.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// One safe line for what a tool call just did, and the tool: only the
/// agent's own description or a file's name, never command text, file
/// contents, prompts or URLs; secrets and personal details masked, 80
/// characters at most.
pub fn step_line(input: &Value) -> Option<(String, String)> {
    let event = input["hook_event_name"].as_str().unwrap_or("PostToolUse");
    let (line, tool) = if event == "UserPromptSubmit" {
        ("Reading your message".to_string(), "prompt".to_string())
    } else {
        let tool = input["tool_name"].as_str()?.to_string();
        let ti = &input["tool_input"];
        let text = |k: &str| ti[k].as_str().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
        let base = |k: &str| ti[k].as_str().and_then(|p| std::path::Path::new(p).file_name()).map(|b| b.to_string_lossy().into_owned());
        let line = match tool.as_str() {
            "Bash" => text("description").unwrap_or_else(|| "Running a command".into()),
            "Read" => base("file_path").map(|b| format!("Reading {b}")).unwrap_or_else(|| "Reading a file".into()),
            "Edit" | "Write" | "MultiEdit" => base("file_path").map(|b| format!("Editing {b}")).unwrap_or_else(|| "Editing a file".into()),
            "NotebookEdit" => base("notebook_path").map(|b| format!("Editing {b}")).unwrap_or_else(|| "Editing a notebook".into()),
            "Grep" | "Glob" => "Searching".into(),
            "WebFetch" | "WebSearch" => "Reading the web".into(),
            "Agent" | "Task" => text("description").unwrap_or_else(|| "Running a helper agent".into()),
            "SendMessage" => "Messaging another session".into(),
            "ToolSearch" => "Loading tools".into(),
            "Skill" => "Using a skill".into(),
            "TodoWrite" | "mcp__ccd_turn__update_plan" => "Updating its task list".into(),
            "mcp__ccd_turn__wrap_up" => "Wrapping up".into(),
            t if t.starts_with("mcp__ccd_") => "Managing sessions".into(),
            t if t.starts_with("mcp__thinktank__") => {
                let reads = ["memory_search", "memory_resume", "memory_recent", "memory_stats", "decision_list", "item_list", "brain_now"];
                if reads.iter().any(|r| t.ends_with(r)) { "Reading thinktank".into() } else { "Saving to thinktank".into() }
            }
            t if t.starts_with("mcp__") => {
                let mut parts = t.splitn(3, "__").skip(1);
                let (server, name) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                if opaque(server) || server.is_empty() { name.to_string() } else { format!("{server}: {name}") }
            }
            other => other.to_string(),
        };
        (line, tool)
    };
    let one: String = line.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let safe = crate::capture::scrub(crate::js::trim(&one));
    Some((crate::format::clip(&safe, 80), crate::format::clip(&tool, 60)))
}

/// PostToolUse (and UserPromptSubmit): tell the running daemon what this
/// session just did. Fire and forget: never starts a daemon, gives up after
/// STEP_WAIT_MS, prints nothing, always exits 0.
fn step(paths: &Paths, input: &Value) {
    let Some((line, tool)) = step_line(input) else { return };
    let msg = json!({
        "op": "step",
        "session": session_of(input),
        "step": line,
        "tool": tool,
        "project": project_for(input),
    });
    let _ = crate::daemon::request_quick(paths, &msg, STEP_WAIT_MS);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_lines_are_safe() {
        let line = |v: Value| step_line(&v).map(|x| x.0);
        assert_eq!(line(json!({ "tool_name": "Bash", "tool_input": { "command": "rm -rf /tmp/x && curl https://u:p@host", "description": "Build the release" } })).as_deref(), Some("Build the release"));
        assert_eq!(line(json!({ "tool_name": "Bash", "tool_input": { "command": "cat secrets.env" } })).as_deref(), Some("Running a command"));
        assert_eq!(line(json!({ "tool_name": "Read", "tool_input": { "file_path": "/Users/x/work/app/src/main.rs" } })).as_deref(), Some("Reading main.rs"));
        assert_eq!(line(json!({ "tool_name": "Edit", "tool_input": { "file_path": "/a/b/settings.json", "old_string": "x", "new_string": "y" } })).as_deref(), Some("Editing settings.json"));
        assert_eq!(line(json!({ "tool_name": "Grep", "tool_input": { "pattern": "password" } })).as_deref(), Some("Searching"));
        assert_eq!(line(json!({ "tool_name": "WebFetch", "tool_input": { "url": "https://example.com/?token=abc" } })).as_deref(), Some("Reading the web"));
        assert_eq!(line(json!({ "tool_name": "Agent", "tool_input": { "description": "Search the repo", "prompt": "long private prompt" } })).as_deref(), Some("Search the repo"));
        assert_eq!(line(json!({ "tool_name": "mcp__thinktank__memory_save", "tool_input": { "text": "private" } })).as_deref(), Some("Saving to thinktank"));
        assert_eq!(line(json!({ "tool_name": "mcp__thinktank__memory_search", "tool_input": { "query": "private" } })).as_deref(), Some("Reading thinktank"));
        assert_eq!(line(json!({ "tool_name": "SendMessage", "tool_input": { "message": "private" } })).as_deref(), Some("Messaging another session"));
        assert_eq!(line(json!({ "tool_name": "mcp__ccd_turn__update_plan", "tool_input": {} })).as_deref(), Some("Updating its task list"));
        assert_eq!(line(json!({ "tool_name": "mcp__ccd_turn__wrap_up", "tool_input": { "recap": "private" } })).as_deref(), Some("Wrapping up"));
        assert_eq!(line(json!({ "tool_name": "mcp__ccd_session__start_session", "tool_input": {} })).as_deref(), Some("Managing sessions"));
        assert_eq!(line(json!({ "tool_name": "ToolSearch", "tool_input": {} })).as_deref(), Some("Loading tools"));
        assert_eq!(line(json!({ "tool_name": "Skill", "tool_input": {} })).as_deref(), Some("Using a skill"));
        assert_eq!(line(json!({ "tool_name": "mcp__claude-artifacts__publish_version", "tool_input": {} })).as_deref(), Some("claude-artifacts: publish_version"));
        assert_eq!(line(json!({ "tool_name": "mcp__18125431-92c4-46a4-b084-f7bdc95784b7__slack_send_message", "tool_input": {} })).as_deref(), Some("slack_send_message"));
        assert_eq!(line(json!({ "hook_event_name": "UserPromptSubmit", "prompt": "private words" })).as_deref(), Some("Reading your message"));
        // A description that carries a secret or an email is masked; long ones are cut.
        let masked = line(json!({ "tool_name": "Bash", "tool_input": { "description": "Use key sk-ant-REDACTEDREDACTEDREDACTED12 for jane@example.com" } })).unwrap();
        assert!(!masked.contains("sk-ant-") && !masked.contains("jane@"), "{masked}");
        let long = line(json!({ "tool_name": "Bash", "tool_input": { "description": "x ".repeat(100) } })).unwrap();
        assert!(long.chars().count() <= 80);
        assert!(step_line(&json!({ "tool_input": {} })).is_none());
    }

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
