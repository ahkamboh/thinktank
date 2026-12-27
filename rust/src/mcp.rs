//! MCP over stdio: the protocol half of `thinktank serve`. The handshake,
//! tool list and argument validation match the Node server (MCP SDK 1.29 +
//! zod); tool calls go to the shared daemon.

use crate::ledger::Ident;
use serde_json::{json, Value};

pub const SERVER_NAME: &str = "thinktank";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const LATEST_PROTOCOL: &str = "2025-11-25";
pub const SUPPORTED_PROTOCOLS: [&str; 5] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

pub const INSTRUCTIONS: &str = "thinktank is the shared, persistent memory for this user across all their AI tools.
Use these tools PROACTIVELY, without being asked:
1. At the START of every session/task, call memory_resume for the active project to load prior context so you do not ask the user to repeat themselves.
2. BEFORE answering anything about past decisions, preferences, setup, or architecture (\"what did we choose/use/decide\"), call memory_search FIRST and prefer stored answers over guessing.
3. When the user states a durable decision, preference, constraint, or fact, call memory_save WITHOUT being asked.
Never store chit-chat, transient one-off requests, or secrets (API keys, tokens, passwords, credentialed URLs).
project = the repo/folder name being worked in.
The user can also type \"tank\" or \"thinktank\" to explicitly ask you to check memory.
4. Track suggestions and approvals: decision_suggest when you propose something or the user approves it, decision_set_status as it moves (building, in_release, live, verified, or declined with the user's reason). Never re-propose a declined idea.
5. brain_now shows who else is working on what; brain_post sets your status, asks another session something or leaves a handoff.";

const SCHEMA_URL: &str = "http://json-schema.org/draft-07/schema#";

fn obj(props: Value, required: &[&str]) -> Value {
    let mut o = json!({ "type": "object", "properties": props });
    if !required.is_empty() {
        o["required"] = json!(required);
    }
    o["additionalProperties"] = json!(false);
    o["$schema"] = json!(SCHEMA_URL);
    o
}

fn s(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}

fn budget() -> Value {
    json!({ "type": "integer", "exclusiveMinimum": 0, "description": "Approx token budget (default 600)." })
}

fn format_prop() -> Value {
    json!({ "type": "string", "enum": ["text", "json"], "description": "text (default) or json for structured output." })
}

fn idem_prop() -> Value {
    s("Optional client-chosen id; repeating a call with the same key does not apply it twice.")
}

fn progress_prop() -> Value {
    json!({ "type": "integer", "minimum": 0, "maximum": 100, "description": "Progress 0-100." })
}

fn eta_prop() -> Value {
    json!({ "type": "string", "description": "Expected finish: an ISO time (2026-12-27T20:30, local time unless a zone is given) or a duration (90m, 2h, 1d)." })
}

fn tool(name: &str, title: &str, desc: &str, schema: Value) -> Value {
    json!({ "name": name, "title": title, "description": desc, "inputSchema": schema, "execution": { "taskSupport": "forbidden" } })
}

/// The tools/list payload: the five Node tools (same names, descriptions and
/// arguments, plus optional `format`), then the v2 tracker and board tools.
pub fn tools() -> Value {
    let kinds = json!(["decision", "fact", "preference", "constraint", "state", "code"]);
    let statuses = json!(crate::items::DECISION_STATUSES);
    json!([
        tool("memory_resume", "Resume project memory",
            "Call at the START of every session/task to load the user's prior context BEFORE doing substantive work. Returns a small, token-budgeted set of the most important things already known about a project (decisions, constraints, preferences) so you never ask the user to repeat themselves. Do this automatically without being asked.",
            obj(json!({
                "project": s("Project / repo name to scope memories to."),
                "tokenBudget": budget(),
                "format": format_prop(),
            }), &[])),
        tool("memory_search", "Search memory",
            "Call this FIRST before answering any question about prior decisions, preferences, setup, or \"what did we choose/use/decide\". Prefer stored answers over guessing. Semantic + keyword search over stored memories (a past decision, a constraint, a snippet). Returns active memories only, packed to a token budget.",
            obj(json!({
                "query": s("What you want to recall."),
                "project": s("Restrict to this project."),
                "tokenBudget": budget(),
                "format": format_prop(),
            }), &["query"])),
        tool("memory_save", "Save to memory",
            "Call automatically whenever the user states something durable to remember (a decision, constraint, preference, fact, state, or code) \u{2014} do not wait to be asked. Persists it so other tools/sessions remember it. The text is stored as one memory, as written (write a self-contained note, up to ~2,000 characters); duplicates merge and a short statement that contradicts an older one supersedes it. Never save chit-chat or secrets.",
            obj(json!({
                "text": s("The thing to remember."),
                "project": s("Project / repo scope."),
                "kind": { "type": "string", "enum": kinds, "description": "Optional memory kind; auto-classified if omitted." },
                "tool": s("Tool that produced this."),
                "model": s("Model that produced this."),
                "source": s("Origin label, e.g. cursor, claude-code, codex, manual."),
                "idempotency_key": idem_prop(),
                "format": format_prop(),
            }), &["text"])),
        tool("memory_recent", "Recent memories",
            "List the most recently observed active memories.",
            obj(json!({
                "project": s("Restrict to this project."),
                "limit": { "type": "integer", "exclusiveMinimum": 0, "maximum": 100, "description": "Max items (default 10)." },
                "format": format_prop(),
            }), &[])),
        tool("memory_stats", "Memory stats",
            "Counts by kind/status, contradictions, and the DB path.",
            obj(json!({ "format": format_prop() }), &[])),
        tool("decision_suggest", "Record a suggestion or approval",
            "Record something you proposed (status suggested) or something the user approved (status approved), with where it came from. Warns if a similar idea was declined before. from_capture confirms a capture (C7) picked up from a conversation: its words become the decision (approved, or declined for a decline). replaces marks an older decision superseded, so only the current one shows. Returns its id, for example D12.",
            obj(json!({
                "title": s("One line: what is suggested or approved (defaults to the capture's words with from_capture)."),
                "project": s("Project / repo scope."),
                "detail": s("Optional longer description."),
                "status": { "type": "string", "enum": statuses, "description": "Starting status (default suggested; approved with from_capture)." },
                "source": s("Where it came from: a ledger row, mockup path or message."),
                "reason": s("Required for declined, parked, superseded or waiting."),
                "suggested_by": s("Who suggested it (defaults to this session)."),
                "decided_by": s("Who approved or declined it."),
                "owner": s("Session that will build it."),
                "team": s("The team that owns it (the board's area)."),
                "links": { "type": "array", "items": { "type": "string" }, "description": "Mockups, files or pages it refers to." },
                "replaces": s("The decision this one replaces, for example D9."),
                "from_capture": s("Confirm this capture, for example C7."),
                "eta": eta_prop(),
                "release": s("Release it ships in (a commit sha; required for live)."),
                "evidence": s("Proof it is live or verified."),
                "idempotency_key": idem_prop(),
            }), &[])),
        tool("decision_set_status", "Move a decision along",
            "Set a tracked item's status: approved, declined (with the user's reason), superseded, waiting (with a reason), building, in_release, live (with the release commit sha), verified or parked (with a reason). Add release, evidence, owner, team, links, progress or ETA as they become known.",
            obj(json!({
                "id": s("The item, for example D12."),
                "status": { "type": "string", "enum": statuses, "description": "New status." },
                "reason": s("Why (required for declined, parked, superseded, waiting)."),
                "release": s("Release it ships in: the commit sha (required for live)."),
                "evidence": s("Proof: a URL, commit, test or screenshot path."),
                "owner": s("Session that owns it now."),
                "team": s("The team that owns it."),
                "links": { "type": "array", "items": { "type": "string" }, "description": "Mockups, files or pages to add." },
                "decided_by": s("Who approved or declined it."),
                "superseded_by": s("The item that replaces it, for example D14."),
                "progress": progress_prop(),
                "eta": eta_prop(),
                "eta_reason": s("Why the ETA moved."),
                "idempotency_key": idem_prop(),
            }), &["id", "status"])),
        tool("decision_list", "List tracked decisions",
            "List suggestions and approvals. status: open (approved, not verified; the default), suggested, waiting, declined, all, or one status. Replaced (superseded) decisions show only with status superseded or all.",
            obj(json!({
                "project": s("Restrict to this project."),
                "status": s("open, suggested, waiting, declined, all, or a single status."),
                "owner": s("Only this owner."),
                "area": s("Only this area."),
                "limit": { "type": "integer", "exclusiveMinimum": 0, "maximum": 200, "description": "Max items (default 30)." },
                "cursor": s("Paging cursor from the last JSON reply."),
                "format": format_prop(),
            }), &[])),
        tool("item_add", "Track a task or an ask",
            "Track work or a request so nothing is forgotten. kind task: something being worked on (owner defaults to you). kind ask: something a person asked (a teammate on Slack, a vendor, a ticket) or that is assigned to the user (owner: their name). Returns its id, for example T7 or A3.",
            obj(json!({
                "kind": { "type": "string", "enum": ["task", "ask", "decision"], "description": "task (default), ask or decision." },
                "title": s("One line: what it is."),
                "project": s("Project / repo scope."),
                "detail": s("Optional longer description."),
                "status": s("Starting status (task: open or working; ask: open)."),
                "owner": s("Who owns it: a session id, an agent, or the user's name."),
                "from": s("For asks: who asked."),
                "source": s("Where it came from: slack, discord, mail, ticket, a ledger row."),
                "link": s("Link to the message or ticket."),
                "area": s("Area, for example CRM or infra."),
                "progress": progress_prop(),
                "eta": eta_prop(),
                "now_doing": s("Short line: what is happening right now."),
                "idempotency_key": idem_prop(),
            }), &["title"])),
        tool("item_update", "Update progress, ETA or status",
            "Update any tracked item (D, A, T or C id): progress 0-100 at each real step, ETA (with eta_reason when it moves), now_doing, status, owner, team, links, release, evidence. A capture (C7) is dismissed with status dismissed. Every change is kept in the item's history.",
            obj(json!({
                "id": s("The item, for example T7, A3 or D12."),
                "progress": progress_prop(),
                "eta": eta_prop(),
                "eta_reason": s("Why the ETA moved (finishing early, slipping because...)."),
                "now_doing": s("Short line: what is happening right now."),
                "status": s("New status (task: open, working, needs, blocked, done, dropped; ask: open, answered, done, stale; capture: dismissed; decision statuses)."),
                "owner": s("New owner."),
                "team": s("The team that owns it."),
                "links": { "type": "array", "items": { "type": "string" }, "description": "Mockups, files or pages to add." },
                "detail": s("Corrected longer description."),
                "release": s("Release it ships in."),
                "evidence": s("Proof it is done."),
                "reason": s("Why (for declined, parked, dropped)."),
                "title": s("Corrected title."),
                "idempotency_key": idem_prop(),
            }), &["id"])),
        tool("item_list", "List tracked items",
            "List tasks, asks and decisions. status: open (default), all, or one status. Filter by kind, project, owner (the user's name for things assigned to them) or area.",
            obj(json!({
                "kind": { "type": "string", "enum": ["task", "ask", "decision", "capture"], "description": "Only this kind (capture: decisions picked up from conversations, to confirm)." },
                "project": s("Restrict to this project."),
                "status": s("open, waiting, all, or a single status."),
                "owner": s("Only this owner."),
                "area": s("Only this area."),
                "limit": { "type": "integer", "exclusiveMinimum": 0, "maximum": 200, "description": "Max items (default 30)." },
                "cursor": s("Paging cursor from the last JSON reply."),
                "format": format_prop(),
            }), &[])),
        tool("brain_now", "Who is working on what",
            "The live board for a project (or everything): active sessions and what they are doing, tasks in progress with progress and ETA, open approvals and asks, asks and handoffs between agents, and the self-audit's warnings.",
            obj(json!({
                "project": s("Restrict to this project."),
                "format": format_prop(),
            }), &[])),
        tool("brain_post", "Post to the live board",
            "kind status: say what you are working on (with title, progress and eta it also tracks your current task). ask: ask another session (or anyone) something. handoff: leave a note for whoever picks this up. answer or done: close an ask or handoff by its ref (N id). heartbeat: just say you are alive during a long job.",
            obj(json!({
                "kind": { "type": "string", "enum": ["status", "ask", "handoff", "note", "answer", "done", "heartbeat"], "description": "What this post is." },
                "text": s("The status, question, note or answer."),
                "project": s("Project / repo scope."),
                "title": s("For status: the task's title (starts a new task when it changes)."),
                "progress": progress_prop(),
                "eta": eta_prop(),
                "eta_reason": s("Why the ETA moved."),
                "state": { "type": "string", "enum": ["working", "needs", "blocked", "idle", "done"], "description": "For status: working, needs (needs the user), blocked, idle or done." },
                "to": s("Session id the ask is for (optional)."),
                "ref": s("For answer/done: the N id; for others: a related item id."),
                "idempotency_key": idem_prop(),
            }), &["kind"])),
    ])
}

// ---------------------------------------------------------------------------
// Argument validation (zod's behavior and messages for these schemas)
// ---------------------------------------------------------------------------

fn type_name(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(n)) => {
            if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0) {
                "number"
            } else {
                "number"
            }
        }
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum Issue {
    Type { code: &'static str, expected: String, received: String, path: Vec<String>, message: String },
    Small { code: &'static str, minimum: i64, r#type: &'static str, inclusive: bool, exact: bool, message: String, path: Vec<String> },
    Big { code: &'static str, maximum: i64, r#type: &'static str, inclusive: bool, exact: bool, message: String, path: Vec<String> },
    Enum { received: String, code: &'static str, options: Vec<String>, path: Vec<String>, message: String },
}

/// Validate `args` against a tool's input schema. Unknown keys are dropped
/// (zod strips them). Returns the cleaned arguments or the error text.
pub fn validate(tool: &Value, args: Option<&Value>) -> Result<Value, String> {
    let name = tool["name"].as_str().unwrap_or("");
    let schema = &tool["inputSchema"];
    let empty = json!({});
    let args = match args {
        None | Some(Value::Null) => &empty,
        Some(v) => v,
    };
    let Some(map) = args.as_object() else {
        let issue = Issue::Type {
            code: "invalid_type",
            expected: "object".into(),
            received: type_name(Some(args)).into(),
            path: vec![],
            message: format!("Expected object, received {}", type_name(Some(args))),
        };
        return Err(fail(name, vec![issue]));
    };
    let props = schema["properties"].as_object().cloned().unwrap_or_default();
    let required: Vec<&str> = schema["required"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let mut issues = Vec::new();
    let mut out = serde_json::Map::new();
    for (key, p) in &props {
        let v = map.get(key);
        let path = vec![key.clone()];
        match v {
            None => {
                if required.contains(&key.as_str()) {
                    let expected = p["type"].as_str().unwrap_or("string");
                    let expected = if expected == "integer" { "number" } else { expected };
                    issues.push(Issue::Type {
                        code: "invalid_type",
                        expected: expected.into(),
                        received: "undefined".into(),
                        path,
                        message: "Required".into(),
                    });
                }
            }
            Some(v) => match p["type"].as_str() {
                Some("string") => {
                    let Some(sv) = v.as_str() else {
                        issues.push(Issue::Type {
                            code: "invalid_type",
                            expected: "string".into(),
                            received: type_name(Some(v)).into(),
                            path,
                            message: format!("Expected string, received {}", type_name(Some(v))),
                        });
                        continue;
                    };
                    if let Some(opts) = p["enum"].as_array() {
                        let opts: Vec<String> = opts.iter().filter_map(|o| o.as_str().map(str::to_string)).collect();
                        if !opts.iter().any(|o| o == sv) {
                            let list = opts.iter().map(|o| format!("'{o}'")).collect::<Vec<_>>().join(" | ");
                            issues.push(Issue::Enum {
                                received: sv.into(),
                                code: "invalid_enum_value",
                                options: opts,
                                path,
                                message: format!("Invalid enum value. Expected {list}, received '{sv}'"),
                            });
                            continue;
                        }
                    }
                    out.insert(key.clone(), v.clone());
                }
                Some("integer") => {
                    let Some(f) = v.as_f64() else {
                        issues.push(Issue::Type {
                            code: "invalid_type",
                            expected: "number".into(),
                            received: type_name(Some(v)).into(),
                            path,
                            message: format!("Expected number, received {}", type_name(Some(v))),
                        });
                        continue;
                    };
                    if f.fract() != 0.0 {
                        issues.push(Issue::Type {
                            code: "invalid_type",
                            expected: "integer".into(),
                            received: "float".into(),
                            path,
                            message: "Expected integer, received float".into(),
                        });
                        continue;
                    }
                    if p.get("exclusiveMinimum").is_some() && f <= 0.0 {
                        issues.push(Issue::Small {
                            code: "too_small",
                            minimum: 0,
                            r#type: "number",
                            inclusive: false,
                            exact: false,
                            message: "Number must be greater than 0".into(),
                            path,
                        });
                        continue;
                    }
                    if let Some(max) = p["maximum"].as_i64() {
                        if f > max as f64 {
                            issues.push(Issue::Big {
                                code: "too_big",
                                maximum: max,
                                r#type: "number",
                                inclusive: true,
                                exact: false,
                                message: format!("Number must be less than or equal to {max}"),
                                path,
                            });
                            continue;
                        }
                    }
                    out.insert(key.clone(), json!(f as i64));
                }
                _ => {
                    out.insert(key.clone(), v.clone());
                }
            },
        }
    }
    if issues.is_empty() {
        Ok(Value::Object(out))
    } else {
        Err(fail(name, issues))
    }
}

fn fail(name: &str, issues: Vec<Issue>) -> String {
    let body = serde_json::to_string_pretty(&issues).unwrap_or_default();
    format!("MCP error -32602: Input validation error: Invalid arguments for tool {name}: {body}")
}

pub fn text_result(text: &str, is_error: bool) -> Value {
    let mut r = json!({ "content": [{ "type": "text", "text": text }] });
    if is_error {
        r["isError"] = json!(true);
    }
    r
}

/// The initialize result (protocol negotiation as in the MCP SDK).
pub fn initialize_result(params: &Value) -> Value {
    let asked = params["protocolVersion"].as_str().unwrap_or("");
    let version = if SUPPORTED_PROTOCOLS.contains(&asked) { asked } else { LATEST_PROTOCOL };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": true } },
        "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
        "instructions": INSTRUCTIONS,
    })
}

/// Who this stdio client is: the MCP clientInfo plus the variables Claude
/// Code and others give their MCP servers. Only these named variables are
/// read; tokens, emails and the like are never touched.
pub fn identify(client_info: &Value) -> Ident {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let name = client_info["name"].as_str().unwrap_or("").to_string();
    let version = client_info["version"].as_str().unwrap_or("").to_string();
    let lname = name.to_lowercase();
    let agent = if env("CLAUDECODE").is_some() || lname.contains("claude-code") {
        "claude-code".to_string()
    } else if lname.contains("cursor") {
        "cursor".into()
    } else if lname.contains("codex") {
        "codex".into()
    } else if lname.contains("claude") {
        "claude-desktop".into()
    } else if lname.is_empty() {
        "mcp-client".into()
    } else {
        lname.clone()
    };
    let entry = env("CLAUDE_CODE_ENTRYPOINT");
    let app = match (name.is_empty(), entry) {
        (false, Some(e)) => format!("{name} {version} via {e}"),
        (false, None) => format!("{name} {version}"),
        (true, Some(e)) => e,
        (true, None) => "unknown".into(),
    };
    let session = env("CLAUDE_CODE_HOST_SESSION_ID")
        .or_else(|| env("CLAUDE_CODE_SESSION_ID"))
        .or_else(|| env("CODEX_SESSION_ID"))
        .unwrap_or_else(|| format!("{agent}-{}", crate::ledger::ulid()));
    let own: Vec<String> = [env("CLAUDE_CODE_HOST_SESSION_ID"), env("CLAUDE_CODE_SESSION_ID")]
        .into_iter()
        .flatten()
        .collect();
    let parent = env("CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS").and_then(|v| {
        v.split([',', ' ', ';'])
            .map(str::trim)
            .filter(|x| !x.is_empty() && !own.iter().any(|o| o == x))
            .last()
            .map(str::to_string)
    });
    let cwd = env("CLAUDE_PROJECT_DIR").or_else(|| std::env::current_dir().ok().map(|p| p.display().to_string()));
    #[cfg(unix)]
    // SAFETY: getppid has no preconditions.
    let pid = Some(unsafe { libc::getppid() } as i64);
    #[cfg(not(unix))]
    let pid = None;
    Ident { agent: Some(agent), app: Some(app), session: Some(session), parent, cwd, pid }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_named(n: &str) -> Value {
        tools().as_array().unwrap().iter().find(|t| t["name"] == n).unwrap().clone()
    }

    #[test]
    fn validation_messages() {
        let t = tool_named("memory_search");
        let err = validate(&t, Some(&json!({}))).unwrap_err();
        assert!(err.starts_with("MCP error -32602: Input validation error: Invalid arguments for tool memory_search: ["));
        assert!(err.contains("\"message\": \"Required\""));
        let ok = validate(&t, Some(&json!({ "query": "x", "extra": 1, "tokenBudget": 50.0 }))).unwrap();
        assert_eq!(ok, json!({ "query": "x", "tokenBudget": 50 }));
        let err = validate(&tool_named("memory_recent"), Some(&json!({ "limit": 500 }))).unwrap_err();
        assert!(err.contains("less than or equal to 100"));
        let err = validate(&tool_named("memory_save"), Some(&json!({ "text": "x", "kind": "nope" }))).unwrap_err();
        assert!(err.contains("invalid_enum_value"));
    }

    #[test]
    fn negotiation() {
        assert_eq!(initialize_result(&json!({ "protocolVersion": "2025-06-18" }))["protocolVersion"], "2025-06-18");
        assert_eq!(initialize_result(&json!({ "protocolVersion": "1999-01-01" }))["protocolVersion"], LATEST_PROTOCOL);
    }
}
