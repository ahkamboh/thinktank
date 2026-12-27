//! Output formatting, ported from packages/mcp-server/src/format.ts. Lengths
//! are UTF-16 units, as in JavaScript, so lines and budgets match the Node
//! version exactly.

use crate::js::{self, estimate_tokens, len16};
use crate::store::Memory;

pub const DEFAULT_TOKEN_BUDGET: i64 = 600;
pub const RESUME_NEWEST_SLOTS: usize = 4;
pub const RESUME_LINE_MAX_CHARS: usize = 280;

#[derive(Clone, Copy, Default)]
pub struct LineOpts {
    pub max_chars: Option<usize>,
    pub show_project: bool,
}

/// `s.tool || s.source` for one provenance entry, as a display string.
fn prov_label(p: &serde_json::Value) -> Option<String> {
    let truthy = |v: &serde_json::Value| -> Option<String> {
        match v {
            serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
            serde_json::Value::Number(n) if n.as_f64() != Some(0.0) => Some(n.to_string()),
            serde_json::Value::Bool(true) => Some("true".into()),
            _ => None,
        }
    };
    truthy(&p["tool"]).or_else(|| truthy(&p["source"]))
}

/// One compact line for a memory, with provenance.
pub fn format_line(m: &Memory, o: LineOpts) -> String {
    let mut tools: Vec<String> = Vec::new();
    for p in m.provenance() {
        if let Some(t) = prov_label(&p) {
            if !tools.contains(&t) {
                tools.push(t);
            }
        }
    }
    let via = if tools.is_empty() { String::new() } else { format!(" (via {})", tools.join(", ")) };
    let seen = if m.seen_count > 1 { format!(" x{}", m.seen_count) } else { String::new() };
    let wher = match (&m.project, o.show_project) {
        (Some(p), true) if !p.is_empty() => format!(" [project: {p}]"),
        _ => String::new(),
    };
    let body = match o.max_chars {
        Some(max) if max > 0 && len16(&m.text) > max => {
            let collapsed = js::collapse_ws(&m.text);
            format!("{}…", js::trim_end(js::slice16(&collapsed, 0, max - 1)))
        }
        _ => m.text.clone(),
    };
    format!("- [{}] {}{}{}{}", m.kind, body, via, seen, wher)
}

/// Pack memories into a token budget in order, skipping any that don't fit.
pub fn pack_to_budget<'a>(mems: &'a [Memory], budget: i64, o: LineOpts, keep_one: bool) -> Vec<&'a Memory> {
    let mut out = Vec::new();
    let mut used: i64 = 0;
    for m in mems {
        let cost = estimate_tokens(&format_line(m, o)) as i64;
        if used + cost > budget && (!out.is_empty() || !keep_one) {
            continue;
        }
        out.push(m);
        used += cost;
    }
    out
}

fn resume_tier(m: &Memory) -> u8 {
    match m.kind.as_str() {
        "constraint" | "preference" => 0,
        "decision" => 1,
        _ => 2,
    }
}

/// Newest few first, then rules, then decisions, then the rest.
pub fn rank_for_resume(mut mems: Vec<Memory>) -> Vec<Memory> {
    mems.sort_by(|a, b| b.last_seen.cmp(&a.last_seen).then(b.id.cmp(&a.id)));
    let rest = mems.split_off(RESUME_NEWEST_SLOTS.min(mems.len()));
    let mut rest = rest;
    rest.sort_by_key(resume_tier);
    mems.extend(rest);
    mems
}

/// Scoped memories, then related ones from other projects with whatever
/// budget is left. Empty string if both are empty.
pub fn render_with_related(scoped: &[Memory], related: &[Memory], budget: i64, o: LineOpts) -> String {
    let mut lines: Vec<String> = Vec::new();
    let packed = pack_to_budget(scoped, budget, o, true);
    lines.extend(packed.iter().map(|m| format_line(m, o)));
    let used = estimate_tokens(&lines.join("\n")) as i64;
    let rel_opts = LineOpts { show_project: true, ..o };
    let rel = pack_to_budget(related, budget - used, rel_opts, packed.is_empty());
    if !rel.is_empty() {
        lines.push("Possibly related, from other projects:".into());
        lines.extend(rel.iter().map(|m| format_line(m, rel_opts)));
    }
    lines.join("\n")
}

/// `clip(s, 160)` from server.ts.
pub fn clip(s: &str, max: usize) -> String {
    let t = js::collapse_ws(s);
    if len16(&t) > max {
        format!("{}…", js::slice16(&t, 0, max - 1))
    } else {
        t
    }
}
