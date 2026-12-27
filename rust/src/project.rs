//! Project names and aliases, ported from packages/core/src/project.ts, plus
//! the importance and recency scores from score.ts.

use crate::js::{self, is_js_space};
use std::collections::HashMap;
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

/// Normalized identity of a project name: case, whitespace and `- _ .` are
/// ignored, so "Think_Tank", "think-tank" and "thinktank" are one project.
pub fn project_key(project: &str) -> String {
    let lower = project.nfkc().collect::<String>().to_lowercase();
    lower
        .chars()
        .filter(|&c| !(is_js_space(c) || c == '.' || c == '_' || c == '-'))
        .collect()
}

/// `projectKey(alias) -> canonical name`.
pub type Aliases = HashMap<String, String>;

/// Build the alias lookup from a JSON object `{ "alias": "canonical" }`.
pub fn normalize_aliases(raw: &serde_json::Map<String, serde_json::Value>) -> Aliases {
    let mut out = Aliases::new();
    for (alias, target) in raw {
        let Some(t) = target.as_str() else { continue };
        if js::trim(t).is_empty() || js::trim(alias).is_empty() {
            continue;
        }
        out.insert(project_key(alias), js::trim(t).to_string());
    }
    out
}

/// Read the optional alias file. Missing or unreadable means no aliases.
pub fn load_aliases(path: &Path) -> Aliases {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Aliases::new();
    };
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(serde_json::Value::Object(m)) => normalize_aliases(&m),
        Ok(_) => Aliases::new(),
        Err(e) => {
            eprintln!(
                "[thinktank] ignoring unreadable project alias file {}: {e}",
                path.display()
            );
            Aliases::new()
        }
    }
}

/// Base importance per memory kind.
pub fn kind_base(kind: &str) -> f64 {
    match kind {
        "decision" => 1.0,
        "constraint" => 0.9,
        "preference" => 0.7,
        "fact" => 0.6,
        "code" => 0.5,
        "state" => 0.4,
        _ => 0.5,
    }
}

/// Stored importance: kind weight plus a sub-linear bump per re-observation.
pub fn base_importance(kind: &str, seen_count: i64) -> f64 {
    kind_base(kind) + ((seen_count - 1).max(0) as f64).ln_1p()
}

/// ~30 days to halve the recency boost.
pub const RECENCY_HALF_LIFE_MS: f64 = 30.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// Recency boost in [0, 1], exponential decay from `last_seen`.
pub fn recency_boost(last_seen: i64, now: i64) -> f64 {
    let age = (now - last_seen).max(0) as f64;
    0.5f64.powf(age / RECENCY_HALF_LIFE_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(project_key("Think_Tank"), "thinktank");
        assert_eq!(project_key(" think-tank "), "thinktank");
        assert_eq!(project_key("fundedroll.landingpage"), "fundedrolllandingpage");
    }

    #[test]
    fn scores() {
        assert_eq!(base_importance("decision", 1), 1.0);
        assert!((base_importance("fact", 3) - (0.6 + 2f64.ln_1p())).abs() < 1e-12);
        assert_eq!(recency_boost(1000, 1000), 1.0);
    }
}
