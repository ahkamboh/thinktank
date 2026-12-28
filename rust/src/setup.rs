//! `thinktank setup`: point an MCP client's config at this binary.
//!
//! JSON configs (Claude Code's `~/.claude.json`, Cursor, Claude Desktop) are
//! edited in place: only the `mcpServers.thinktank` value changes and every
//! other byte of the file stays as it was. A timestamped backup is written
//! first, and the new file replaces the old one atomically. Codex's TOML gets
//! the same `[mcp_servers.thinktank]` table the Node edition writes.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
}

pub fn config_path(client: &str) -> Option<PathBuf> {
    let h = home();
    Some(match client {
        "claude" => h.join(".claude.json"),
        "cursor" => h.join(".cursor").join("mcp.json"),
        "codex" => h.join(".codex").join("config.toml"),
        "claude-desktop" => {
            if cfg!(target_os = "macos") {
                h.join("Library/Application Support/Claude/claude_desktop_config.json")
            } else if cfg!(windows) {
                h.join("AppData").join("Roaming").join("Claude").join("claude_desktop_config.json")
            } else {
                h.join(".config/Claude/claude_desktop_config.json")
            }
        }
        _ => return None,
    })
}

// ---- A tiny JSON scanner that records byte spans ---------------------------

fn ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

fn string_end(b: &[u8], mut i: usize) -> Result<usize, String> {
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    Err("unterminated string".into())
}

fn value_end(b: &[u8], i: usize) -> Result<usize, String> {
    let i = ws(b, i);
    match b.get(i) {
        Some(b'"') => string_end(b, i),
        Some(b'{') | Some(b'[') => {
            let mut depth = 0i32;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j = string_end(b, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            Err("unterminated object".into())
        }
        Some(_) => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            Ok(j)
        }
        None => Err("unexpected end".into()),
    }
}

struct Entry {
    key: String,
    key_start: usize,
    val_start: usize,
    val_end: usize,
}

/// Entries of the object whose `{` is at `i`.
fn entries(b: &[u8], i: usize) -> Result<Vec<Entry>, String> {
    if b.get(i) != Some(&b'{') {
        return Err("expected an object".into());
    }
    let mut out = Vec::new();
    let mut j = ws(b, i + 1);
    if b.get(j) == Some(&b'}') {
        return Ok(out);
    }
    loop {
        j = ws(b, j);
        let j0 = j;
        let ke = string_end(b, j)?;
        let key: String = serde_json::from_slice(&b[j..ke]).map_err(|e| e.to_string())?;
        j = ws(b, ke);
        if b.get(j) != Some(&b':') {
            return Err("expected ':'".into());
        }
        let vs = ws(b, j + 1);
        let ve = value_end(b, vs)?;
        out.push(Entry { key, key_start: j0, val_start: vs, val_end: ve });
        j = ws(b, ve);
        match b.get(j) {
            Some(b',') => j += 1,
            Some(b'}') => return Ok(out),
            _ => return Err("expected ',' or '}'".into()),
        }
    }
}

fn indent_at(text: &str, pos: usize) -> String {
    let line_start = text[..pos].rfind('\n').map(|p| p + 1).unwrap_or(0);
    text[line_start..].chars().take_while(|c| *c == ' ' || *c == '\t').collect()
}

fn pretty(v: &Value, indent: &str) -> String {
    // Keep "command" before "args" (serde_json would sort the keys).
    let s = match (v.get("command"), v.get("args")) {
        (Some(c), Some(a)) if v.as_object().is_some_and(|o| o.len() == 2) => format!(
            "{{\n  \"command\": {},\n  \"args\": {}\n}}",
            serde_json::to_string(c).unwrap_or_default(),
            serde_json::to_string(a).unwrap_or_default()
        ),
        _ => serde_json::to_string_pretty(v).unwrap_or_default(),
    };
    s.replace('\n', &format!("\n{indent}"))
}

/// The config text with `mcpServers.thinktank` set to `entry`.
pub fn set_json_entry(text: &str, entry: &Value) -> Result<String, String> {
    set_json_key(text, "mcpServers", "thinktank", entry)
}

/// The JSON text with `outer.inner` set to `value`; every other byte kept.
pub fn set_json_key(text: &str, outer: &str, inner: &str, value: &Value) -> Result<String, String> {
    let src = if text.trim().is_empty() { "{}" } else { text };
    serde_json::from_str::<Value>(src).map_err(|e| format!("config is not valid JSON: {e}"))?;
    let b = src.as_bytes();
    let top_at = ws(b, 0);
    let top = entries(b, top_at)?;
    let q = |k: &str| serde_json::to_string(k).unwrap_or_default();
    let out = match top.iter().find(|e| e.key == outer) {
        Some(ms) if b.get(ms.val_start) == Some(&b'{') => {
            let servers = entries(b, ms.val_start)?;
            match servers.iter().find(|e| e.key == inner) {
                Some(t) => {
                    let ind = indent_at(src, t.val_start);
                    format!("{}{}{}", &src[..t.val_start], pretty(value, &ind), &src[t.val_end..])
                }
                None => {
                    let ind = format!("{}  ", indent_at(src, ms.val_start));
                    let comma = if servers.is_empty() { "" } else { "," };
                    let at = ms.val_start + 1;
                    format!("{}\n{ind}{}: {}{comma}{}", &src[..at], q(inner), pretty(value, &ind), &src[at..])
                }
            }
        }
        Some(_) => return Err(format!("{outer} is not an object")),
        None => {
            let at = top_at + 1;
            let comma = if top.is_empty() { "" } else { "," };
            format!("{}\n  {}: {{\n    {}: {}\n  }}{comma}{}", &src[..at], q(outer), q(inner), pretty(value, "    "), &src[at..])
        }
    };
    let check: Value = serde_json::from_str(&out).map_err(|e| format!("edit produced invalid JSON: {e}"))?;
    if &check[outer][inner] != value {
        return Err("edit did not land".into());
    }
    Ok(out)
}

/// The JSON text without `outer.inner`; every other byte kept. Removing a key
/// that `set_json_key` added gives back the text exactly as it was.
pub fn remove_json_key(text: &str, outer: &str, inner: &str) -> Result<String, String> {
    serde_json::from_str::<Value>(text).map_err(|e| format!("config is not valid JSON: {e}"))?;
    let b = text.as_bytes();
    let top = entries(b, ws(b, 0))?;
    let Some(ms) = top.iter().find(|e| e.key == outer && b.get(e.val_start) == Some(&b'{')) else {
        return Ok(text.to_string());
    };
    let items = entries(b, ms.val_start)?;
    let Some(i) = items.iter().position(|e| e.key == inner) else {
        return Ok(text.to_string());
    };
    let out = if i + 1 < items.len() {
        format!("{}{}", &text[..items[i].key_start], &text[items[i + 1].key_start..])
    } else if i > 0 {
        format!("{}{}", &text[..items[i - 1].val_end], &text[items[i].val_end..])
    } else {
        format!("{}{}", &text[..ms.val_start + 1], &text[items[i].val_end..])
    };
    let check: Value = serde_json::from_str(&out).map_err(|e| format!("edit produced invalid JSON: {e}"))?;
    if check[outer].get(inner).is_some() {
        return Err("edit did not land".into());
    }
    Ok(out)
}

/// Settings text with thinktank's hooks added (or, with `remove`, taken out),
/// keeping every other hook the user has.
pub fn set_hooks(text: &str, exe: &str, with_prompt: bool, remove: bool) -> Result<String, String> {
    set_hooks_with(text, exe, with_prompt, false, remove)
}

/// As set_hooks, plus the PostToolUse step hook when `with_steps`.
pub fn set_hooks_with(text: &str, exe: &str, with_prompt: bool, with_steps: bool, remove: bool) -> Result<String, String> {
    let mut out = if text.trim().is_empty() { "{}\n".to_string() } else { text.to_string() };
    serde_json::from_str::<Value>(&out).map_err(|e| format!("config is not valid JSON: {e}"))?;
    let events: Vec<(&str, Value)> = if remove {
        ["SessionStart", "PreCompact", "Stop", "UserPromptSubmit", "PostToolUse"].iter().map(|e| (*e, json!([]))).collect()
    } else {
        crate::hooks::hook_entries(exe, with_prompt, with_steps)
    };
    // The user's hook groups are never re-rendered: thinktank's group is cut
    // out or appended as bytes, so remove after add gives back the file exactly.
    for (event, ours) in &events {
        // An event that holds only thinktank's hook keeps its place: its array
        // is rewritten where it stands, so re-running setup changes nothing.
        let add = ours.as_array().cloned().unwrap_or_default();
        if !remove && !add.is_empty() {
            if let Some(els) = hook_array(&out, event)? {
                let all_ours = !els.is_empty()
                    && els.iter().all(|(s, e)| serde_json::from_str::<Value>(&out[*s..*e]).map(|g| is_ours(&g)).unwrap_or(false));
                if all_ours {
                    out = set_json_key(&out, "hooks", event, &Value::Array(add))?;
                    continue;
                }
            }
        }
        loop {
            let Some(els) = hook_array(&out, event)? else { break };
            let mut at = None;
            for (k, (s, e)) in els.iter().enumerate() {
                let g: Value = serde_json::from_str(&out[*s..*e]).map_err(|e| e.to_string())?;
                if is_ours(&g) {
                    at = Some(k);
                    break;
                }
            }
            let Some(k) = at else { break };
            out = if els.len() == 1 {
                remove_json_key(&out, "hooks", event)?
            } else if k + 1 < els.len() {
                format!("{}{}", &out[..els[k].0], &out[els[k + 1].0..])
            } else {
                format!("{}{}", &out[..els[k - 1].1], &out[els[k].1..])
            };
        }
        let add = ours.as_array().cloned().unwrap_or_default();
        if add.is_empty() {
            continue;
        }
        out = match hook_array(&out, event)? {
            Some(els) if !els.is_empty() => {
                let last = els[els.len() - 1].1;
                let ind = indent_at(&out, els[0].0);
                let tail: String = add.iter().map(|g| format!(",\n{ind}{}", pretty(g, &ind))).collect();
                format!("{}{tail}{}", &out[..last], &out[last..])
            }
            _ => set_json_key(&out, "hooks", event, &Value::Array(add))?,
        };
    }
    let check: Value = serde_json::from_str(&out).map_err(|e| format!("edit produced invalid JSON: {e}"))?;
    for (event, ours) in &events {
        let have = check["hooks"][*event].as_array().cloned().unwrap_or_default();
        let n = have.iter().filter(|g| is_ours(g)).count();
        if n != ours.as_array().map_or(0, |a| a.len()) {
            return Err("edit did not land".into());
        }
    }
    Ok(out)
}

fn is_ours(g: &Value) -> bool {
    let s = g.to_string();
    [" hook session-start", " hook pre-compact", " hook stop", " hook prompt", " hook step"].iter().any(|m| s.contains(m))
}

/// Byte ranges of the elements of the array whose `[` is at `i`.
fn elements(b: &[u8], i: usize) -> Result<Vec<(usize, usize)>, String> {
    if b.get(i) != Some(&b'[') {
        return Err("expected an array".into());
    }
    let mut out = Vec::new();
    let mut j = ws(b, i + 1);
    if b.get(j) == Some(&b']') {
        return Ok(out);
    }
    loop {
        let s = ws(b, j);
        let e = value_end(b, s)?;
        out.push((s, e));
        j = ws(b, e);
        match b.get(j) {
            Some(b',') => j += 1,
            Some(b']') => return Ok(out),
            _ => return Err("expected ',' or ']'".into()),
        }
    }
}

/// The elements of `hooks.<event>`, when that is an array.
fn hook_array(text: &str, event: &str) -> Result<Option<Vec<(usize, usize)>>, String> {
    let b = text.as_bytes();
    let top = entries(b, ws(b, 0))?;
    let Some(h) = top.iter().find(|e| e.key == "hooks" && b.get(e.val_start) == Some(&b'{')) else {
        return Ok(None);
    };
    let evs = entries(b, h.val_start)?;
    let Some(ev) = evs.iter().find(|e| e.key == event && b.get(e.val_start) == Some(&b'[')) else {
        return Ok(None);
    };
    Ok(Some(elements(b, ev.val_start)?))
}

/// Codex: set or add the `[mcp_servers.thinktank]` table.
pub fn set_toml_entry(text: &str, command: &str, args: &[String]) -> String {
    let marker = "[mcp_servers.thinktank]";
    let cmd = format!("command = {}", serde_json::to_string(command).unwrap_or_default());
    let args = format!(
        "args = [{}]",
        args.iter().map(|a| serde_json::to_string(a).unwrap_or_default()).collect::<Vec<_>>().join(", ")
    );
    if let Some(start) = text.find(marker) {
        let body_start = start + marker.len();
        let rest = &text[body_start..];
        let end = rest
            .match_indices('\n')
            .map(|(i, _)| i + 1)
            .find(|&i| rest[i..].trim_start_matches([' ', '\t']).starts_with('['))
            .map(|i| body_start + i)
            .unwrap_or(text.len());
        let body: Vec<String> = text[body_start..end]
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("command") || t.starts_with("args"))
            })
            .map(str::to_string)
            .collect();
        let kept = body.into_iter().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
        let kept = if kept.is_empty() { String::new() } else { format!("{kept}\n") };
        let tail = &text[end..];
        let sep = if tail.is_empty() { "" } else { "\n" };
        format!("{}{marker}\n{cmd}\n{args}\n{kept}{sep}{tail}", &text[..start])
    } else {
        let sep = if text.is_empty() { "" } else if text.ends_with('\n') { "\n" } else { "\n\n" };
        format!("{text}{sep}{marker}\n{cmd}\n{args}\n")
    }
}

fn backup_and_write(path: &Path, new_text: &str) -> Result<PathBuf, String> {
    let stamp = crate::js::now_ms();
    let backup = path.with_file_name(format!(
        "{}.bak-thinktank-{stamp}",
        path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
    ));
    if path.exists() {
        std::fs::copy(path, &backup).map_err(|e| format!("backup failed: {e}"))?;
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("tmp-thinktank-{stamp}"));
    std::fs::write(&tmp, new_text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(backup)
}

fn hooks_cli(args: &[String], dry: bool) -> i32 {
    let remove = args.iter().any(|a| a == "--remove-hooks");
    let with_prompt = args.iter().any(|a| a == "--with-prompt");
    let with_steps = args.iter().any(|a| a == "--with-steps");
    let path = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".claude").join("settings.json"));
    let exe = match std::env::current_exe().and_then(|p| p.canonicalize()) {
        Ok(p) => p.display().to_string(),
        Err(e) => {
            eprintln!("cannot find this binary: {e}");
            return 1;
        }
    };
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    match set_hooks_with(&old, &exe, with_prompt, with_steps, remove) {
        Err(e) => {
            eprintln!("{} not changed: {e}", path.display());
            1
        }
        Ok(n) if n == old => {
            println!("{}: nothing to change", path.display());
            0
        }
        Ok(n) if dry => {
            println!("would write {}:\n{n}", path.display());
            0
        }
        Ok(n) => match backup_and_write(&path, &n) {
            Ok(b) => {
                println!("{} {} thinktank hooks (backup: {})", path.display(), if remove { "no longer has" } else { "now has" }, b.display());
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
    }
}

fn desktop_running() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    std::process::Command::new("pgrep")
        .args(["-x", "Claude"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn run_cli(args: &[String]) -> i32 {
    let dry = args.iter().any(|a| a == "--dry-run" || a == "--print");
    if args.iter().any(|a| a == "--hooks" || a == "--remove-hooks") {
        return hooks_cli(args, dry);
    }
    let explicit = args.iter().position(|a| a == "--config").and_then(|i| args.get(i + 1)).map(PathBuf::from);
    let clients: Vec<&str> = ["claude", "cursor", "codex", "claude-desktop"]
        .into_iter()
        .filter(|c| args.iter().any(|a| a == &format!("--{c}")))
        .collect();
    if clients.is_empty() {
        eprintln!("usage: thinktank setup --claude|--cursor|--codex|--claude-desktop [--config <file>] [--dry-run]");
        return 2;
    }
    let exe = match std::env::current_exe().and_then(|p| p.canonicalize()) {
        Ok(p) => p.display().to_string(),
        Err(e) => {
            eprintln!("cannot find this binary: {e}");
            return 1;
        }
    };
    let entry = json!({ "command": exe, "args": ["serve"] });
    let mut code = 0;
    for c in clients {
        let Some(path) = explicit.clone().or_else(|| config_path(c)) else { continue };
        if c == "claude-desktop" && !dry && desktop_running() {
            eprintln!("{c}: Claude Desktop is running and rewrites {} when it quits; quit it first.", path.display());
            code = 1;
            continue;
        }
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let new = if c == "codex" {
            Ok(set_toml_entry(&old, &exe, &["serve".to_string()]))
        } else {
            set_json_entry(&old, &entry)
        };
        match new {
            Err(e) => {
                eprintln!("{c}: {} not changed: {e}", path.display());
                code = 1;
            }
            Ok(n) if n == old => println!("{c}: {} already points at {exe}", path.display()),
            Ok(n) if dry => println!("{c}: would set thinktank in {} to {exe} serve", path.display()),
            Ok(n) => match backup_and_write(&path, &n) {
                Ok(b) => println!("{c}: {} now runs {exe} serve (backup: {})", path.display(), b.display()),
                Err(e) => {
                    eprintln!("{c}: {e}");
                    code = 1;
                }
            },
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_edit_keeps_everything_else() {
        let e = json!({ "command": "/bin/tt", "args": ["serve"] });
        let src = "{\n  \"a\": 1,\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"},\n    \"thinktank\": {\"command\": \"node\", \"args\": [\"cli.js\", \"serve\"]}\n  },\n  \"z\": [1, 2]\n}\n";
        let out = set_json_entry(src, &e).unwrap();
        assert!(out.starts_with("{\n  \"a\": 1,\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"},\n    \"thinktank\": {"));
        assert!(out.ends_with("  },\n  \"z\": [1, 2]\n}\n"));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["mcpServers"]["thinktank"], e);
        assert_eq!(v["mcpServers"]["other"]["command"], "x");
        // Missing server and missing block both get added.
        let v2: Value = serde_json::from_str(&set_json_entry("{\"mcpServers\": {}}", &e).unwrap()).unwrap();
        assert_eq!(v2["mcpServers"]["thinktank"], e);
        let v3: Value = serde_json::from_str(&set_json_entry("{\"x\": true}", &e).unwrap()).unwrap();
        assert_eq!(v3["x"], true);
        assert_eq!(v3["mcpServers"]["thinktank"], e);
        assert!(set_json_entry("{not json", &e).is_err());
    }

    #[test]
    fn hooks_edit_keeps_other_hooks() {
        let src = "{\n  \"model\": \"x\",\n  \"hooks\": {\n    \"PreToolUse\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"guard\"}]}],\n    \"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}]\n  }\n}\n";
        let added = set_hooks(src, "/bin/tt", false, false).unwrap();
        let v: Value = serde_json::from_str(&added).unwrap();
        assert_eq!(v["model"], "x");
        assert_eq!(v["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "guard");
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(v["hooks"]["SessionStart"][0]["hooks"][0]["command"], "/bin/tt hook session-start");
        // Idempotent, then removable without touching the user's hooks.
        assert_eq!(set_hooks(&added, "/bin/tt", false, false).unwrap(), added);
        let removed: Value = serde_json::from_str(&set_hooks(&added, "/bin/tt", false, true).unwrap()).unwrap();
        assert_eq!(removed["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert_eq!(removed["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
        assert!(removed["hooks"].get("SessionStart").is_none());
        assert_eq!(removed["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "guard");
        // On a file written the way Claude Code writes it (2-space JSON), remove
        // after add is the original text, byte for byte.
        let pretty_src = serde_json::to_string_pretty(&serde_json::from_str::<Value>(src).unwrap()).unwrap() + "\n";
        let added = set_hooks(&pretty_src, "/bin/tt", false, false).unwrap();
        assert_eq!(set_hooks(&added, "/bin/tt", false, true).unwrap(), pretty_src);
        let with_prompt = set_hooks(&pretty_src, "/bin/tt", true, false).unwrap();
        assert_eq!(set_hooks(&with_prompt, "/bin/tt", true, true).unwrap(), pretty_src);
        // Adding the step hook to an installed file touches nothing else, and
        // remove takes it out with the rest.
        let installed = set_hooks(&pretty_src, "/bin/tt", false, false).unwrap();
        let steps = set_hooks_with(&installed, "/bin/tt", false, true, false).unwrap();
        let v: Value = serde_json::from_str(&steps).unwrap();
        assert_eq!(v["hooks"]["PostToolUse"][0]["matcher"], "*");
        assert_eq!(v["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "/bin/tt hook step");
        assert_eq!(set_hooks_with(&steps, "/bin/tt", false, true, true).unwrap(), pretty_src);
        // Re-running setup without --with-steps leaves an installed step hook alone.
        assert_eq!(set_hooks_with(&steps, "/bin/tt", false, false, false).unwrap(), steps);
    }

    #[test]
    fn hooks_never_rerender_user_groups() {
        // Keys out of sorted order and a one-line array: both must survive as written.
        let user_stop = "{\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"say done\",\n            \"async\": true\n          }\n        ]\n      }";
        let src = format!(
            "{{\n  \"hooks\": {{\n    \"SessionStart\": [{{\"matcher\": \"\", \"hooks\": [{{\"type\": \"command\", \"command\": \"a\"}}]}}],\n    \"Stop\": [\n      {user_stop}\n    ]\n  }},\n  \"z\": 1\n}}\n"
        );
        let added = set_hooks(&src, "/bin/tt", false, false).unwrap();
        assert!(added.contains(user_stop));
        assert!(added.contains("[{\"matcher\": \"\", \"hooks\": [{\"type\": \"command\", \"command\": \"a\"}]}"));
        let v: Value = serde_json::from_str(&added).unwrap();
        assert_eq!(v["hooks"]["Stop"][1]["hooks"][0]["command"], "/bin/tt hook stop");
        assert_eq!(v["hooks"]["SessionStart"][1]["hooks"][0]["command"], "/bin/tt hook session-start");
        assert_eq!(set_hooks(&added, "/bin/tt", false, false).unwrap(), added);
        assert_eq!(set_hooks(&added, "/bin/tt", false, true).unwrap(), src);
        // Ours first in an event still comes out cleanly.
        let first = "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"/bin/tt hook stop\"}]}, {\"hooks\": []}]}}";
        assert_eq!(set_hooks(first, "/bin/tt", false, true).unwrap(), "{\"hooks\": {\"Stop\": [{\"hooks\": []}]}}");
    }

    #[test]
    fn remove_key_keeps_other_bytes() {
        let src = "{\n  \"hooks\": {\n    \"A\": [1],\n    \"B\": [2],\n    \"C\": [3]\n  },\n  \"x\": 1\n}\n";
        assert_eq!(remove_json_key(src, "hooks", "A").unwrap(), "{\n  \"hooks\": {\n    \"B\": [2],\n    \"C\": [3]\n  },\n  \"x\": 1\n}\n");
        assert_eq!(remove_json_key(src, "hooks", "B").unwrap(), "{\n  \"hooks\": {\n    \"A\": [1],\n    \"C\": [3]\n  },\n  \"x\": 1\n}\n");
        assert_eq!(remove_json_key(src, "hooks", "C").unwrap(), "{\n  \"hooks\": {\n    \"A\": [1],\n    \"B\": [2]\n  },\n  \"x\": 1\n}\n");
        assert_eq!(remove_json_key(src, "hooks", "Z").unwrap(), src);
        let one = "{\"hooks\": {\"A\": [1]}}";
        assert_eq!(remove_json_key(one, "hooks", "A").unwrap(), "{\"hooks\": {}}");
    }

    #[test]
    fn toml_edit() {
        let src = "model = \"x\"\n\n[mcp_servers.thinktank]\ncommand = \"node\"\nargs = [\"cli.js\", \"serve\"]\nenv = { A = \"1\" }\n\n[other]\nk = 1\n";
        let out = set_toml_entry(src, "/bin/tt", &["serve".into()]);
        assert!(out.contains("[mcp_servers.thinktank]\ncommand = \"/bin/tt\"\nargs = [\"serve\"]\nenv = { A = \"1\" }\n"));
        assert!(out.contains("[other]\nk = 1\n"));
        assert!(out.starts_with("model = \"x\"\n"));
        let fresh = set_toml_entry("", "/bin/tt", &["serve".into()]);
        assert_eq!(fresh, "[mcp_servers.thinktank]\ncommand = \"/bin/tt\"\nargs = [\"serve\"]\n");
    }
}
