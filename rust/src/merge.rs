//! The contradiction and "adds information" heuristics, ported from
//! packages/core/src/merge.ts. The ingest flow itself lives in store.rs
//! because it runs inside one database transaction.

use crate::extract::split_sentences;
use crate::js::{len16, OrderedSet, WS};
use regex::Regex;
use std::sync::OnceLock;

/// Cosine at/above which two memories MAY be the same memory.
pub const DEDUPE_THRESHOLD: f64 = 0.92;
/// Minimum cosine for two memories to be considered for a conflict.
pub const CONFLICT_SIM_MIN: f64 = 0.4;

/// Kinds whose values can contradict each other.
pub fn conflictable(kind: &str) -> bool {
    matches!(kind, "decision" | "preference" | "constraint" | "fact")
}

const STOPWORDS: &[&str] = &[
    "the", "a", "an", "we", "i", "you", "they", "it", "our", "my", "your", "its", "their", "his",
    "her", "him", "them", "me", "us", "he", "she", "for", "to", "of", "in", "on", "at", "by",
    "with", "and", "or", "but", "is", "are", "was", "were", "be", "been", "being", "will",
    "shall", "now", "this", "that", "these", "those", "use", "using", "used", "uses", "should",
    "would", "could", "do", "does", "did", "have", "has", "had", "instead", "rather", "than",
    "over", "not", "no", "all", "any", "so", "then", "team", "project", "repo", "app", "decided",
    "decision", "go", "going", "went", "prefer", "prefers", "preferred", "chose", "choose",
    "pick", "picked", "switch", "switched", "adopt", "adopted", "standardize", "standardise",
    "let's", "lets", "always", "never", "must", "only", "about", "regarding", "also", "just",
    "still", "already", "currently", "new", "old", "here", "there", "which", "what", "who",
    "when", "where", "how", "why", "can", "may", "might", "get", "got", "make", "made", "like",
    "each", "every", "some", "more", "most", "other", "such", "own", "same", "very", "too",
    "via", "into", "from", "as", "if", "because", "since", "while", "up", "out", "off", "per",
    "etc", "e.g", "i.e", "one", "both", "either", "keep", "need", "needs", "want", "wants",
    "thing", "things", "way",
];

const MONTHS: &[&str] = &[
    "jan", "january", "feb", "february", "mar", "march", "apr", "april", "may", "jun", "june",
    "jul", "july", "aug", "august", "sep", "sept", "september", "oct", "october", "nov",
    "november", "dec", "december", "today", "yesterday", "tomorrow",
];

const ANTONYMS: &[(&str, &str)] = &[
    ("read-only", "writable"),
    ("readonly", "writable"),
    ("enabled", "disabled"),
    ("required", "optional"),
    ("public", "private"),
    ("sync", "async"),
    ("synchronous", "asynchronous"),
    ("allowed", "forbidden"),
    ("mutable", "immutable"),
    ("on", "off"),
];

const ATOMIC_MAX_CHARS: usize = 240;
const SAME_CONTEXT_MIN: f64 = 0.5;
const OPPOSED_CONTEXT_MIN: f64 = 0.34;

struct Patterns {
    ws_split: Regex,
    part_split: Regex,
    dateish: Regex,
    choice_verb: Regex,
    value_end: Regex,
    alt_marker: Regex,
    not_prefix: Regex,
    prefer_over: Regex,
    predicate: Regex,
}

fn p() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let re = |s: &str| Regex::new(s).expect("merge pattern");
        let b = r"(?-u:\b)";
        let stop_cls = r#"[^,;:!?()\[\]{}"“”]"#;
        Patterns {
            ws_split: re(&format!("[{WS}]+")),
            part_split: re(r"[^A-Za-z0-9.+#-]+"),
            dateish: re(r"^[0-9]+(?:st|nd|rd|th)?$"),
            choice_verb: re(&format!(r"(?is){b}(?:use|uses|using|used|adopt|adopts|adopted|adopting|chose|choose|chooses|choosing|pick|picks|picked|picking|prefer|prefers|preferred|go with|goes with|going with|went with|switch to|switches to|switched to|switching to|move to|moved to|migrate to|migrated to|standardi[sz]e on|standardi[sz]ed on)[{WS}]+(.*)$")),
            value_end: re(&format!(r#"(?i)[,;:!?()\[\]{{}}"“”]|\.(?:[{WS}]|$)|[{WS}](?:for|as|in|on|at|to|with|within|from|by|via|because|since|so|when|while|where|which|that|and|but|or|instead|rather|over|than|not|across|throughout|inside|everywhere|now|only|if|unless|until){b}"#)),
            alt_marker: re(&format!(r"(?i){b}(?:instead of|rather than|in place of|in favou?r of|replacing|not)[{WS}]+({stop_cls}+)")),
            not_prefix: re(&format!(r"(?i)^not[{WS}]")),
            prefer_over: re(&format!(r"(?i){b}prefer(?:s|red)?[{WS}]+[^,;:!?]+?[{WS}]+(?:over|to)[{WS}]+({stop_cls}+)")),
            predicate: re(&format!(r"(?i){b}(?:is|are|was|were|be|should be|must be|stays?|remains?)[{WS}]+(?:now[{WS}]+|still[{WS}]+|always[{WS}]+)?(not[{WS}]+|never[{WS}]+)?([a-z][a-z-]+)")),
        }
    })
}

fn is_dateish(t: &str) -> bool {
    MONTHS.contains(&t) || p().dateish.is_match(t)
}

/// Lowercase, strip punctuation, naive singularization.
fn norm(token: &str) -> String {
    let lower = token.to_lowercase();
    let kept: String = lower
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '+' | '#' | '-'))
        .collect();
    let t = kept.trim_start_matches(['.', '+', '-']);
    let t = t.trim_end_matches(['.', '-']);
    if t.len() > 3 && t.ends_with('s') && !t.ends_with("ss") {
        return t[..t.len() - 1].to_string();
    }
    t.to_string()
}

/// Content tokens of a phrase: normalized, minus stopwords.
fn tokens_of(text: &str, max_words: usize) -> Vec<String> {
    let mut out = Vec::new();
    let p = p();
    for w in p.ws_split.split(text).take(max_words) {
        for part in p.part_split.split(w) {
            let n = norm(part);
            if !n.is_empty() && !STOPWORDS.contains(&n.as_str()) {
                out.push(n);
            }
        }
    }
    out
}

struct Statement {
    value: OrderedSet,
    alts: OrderedSet,
    context: OrderedSet,
}

fn phrase_tokens(rest: &str, max_words: usize) -> Vec<String> {
    let padded = format!(" {rest}");
    match p().value_end.find(&padded) {
        Some(m) => tokens_of(&padded[..m.start()], max_words),
        None => tokens_of(&padded, max_words),
    }
}

fn parse_statement(text: &str) -> Statement {
    let pt = p();
    let mut value = OrderedSet::new();
    if let Some(c) = pt.choice_verb.captures(text) {
        if let Some(rest) = c.get(1).filter(|m| !m.as_str().is_empty()) {
            for t in phrase_tokens(rest.as_str(), 4) {
                value.insert(t);
            }
        }
    }
    let mut alts = OrderedSet::new();
    for c in pt.alt_marker.captures_iter(text) {
        let words = if pt.not_prefix.is_match(&c[0]) { 1 } else { 3 };
        for t in phrase_tokens(&c[1], words) {
            alts.insert(t);
        }
    }
    if let Some(c) = pt.prefer_over.captures(text) {
        if let Some(m) = c.get(1).filter(|m| !m.as_str().is_empty()) {
            for t in phrase_tokens(m.as_str(), 2) {
                alts.insert(t);
            }
        }
    }
    let mut context = OrderedSet::new();
    for t in tokens_of(text, usize::MAX) {
        if t.len() < 3 || is_dateish(&t) || value.contains(&t) || alts.contains(&t) {
            continue;
        }
        context.insert(t);
    }
    Statement { value, alts, context }
}

fn intersects(a: &OrderedSet, b: &OrderedSet) -> bool {
    a.iter().any(|x| b.contains(x))
}

fn jaccard(a: &OrderedSet, b: &OrderedSet) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let shared = a.iter().filter(|x| b.contains(x)).count();
    shared as f64 / (a.len() + b.len() - shared) as f64
}

fn without(set: &OrderedSet, token: &str) -> OrderedSet {
    let mut out = set.clone();
    out.remove(token);
    out
}

struct Predicate {
    negated: bool,
    pred: String,
}

fn predicate_of(text: &str) -> Option<Predicate> {
    let c = p().predicate.captures(text)?;
    Some(Predicate {
        negated: c.get(1).is_some_and(|m| !m.as_str().is_empty()),
        pred: norm(&c[2]),
    })
}

fn antonym_of(a: &str, b: &str) -> bool {
    ANTONYMS
        .iter()
        .any(|(x, y)| (a == *x && b == *y) || (a == *y && b == *x))
}

fn is_atomic_statement(text: &str) -> bool {
    len16(text) <= ATOMIC_MAX_CHARS && split_sentences(text).len() <= 1
}

/// Do these two statements assert contradictory values?
pub fn contradicts(a_text: &str, b_text: &str) -> bool {
    if !is_atomic_statement(a_text) || !is_atomic_statement(b_text) {
        return false;
    }
    let a = parse_statement(a_text);
    let b = parse_statement(b_text);

    if !a.value.is_empty() && !b.value.is_empty() {
        if intersects(&a.value, &b.value) {
            return false;
        }
        let sim = jaccard(&a.context, &b.context);
        let opposed = intersects(&b.alts, &a.value) || intersects(&a.alts, &b.value);
        if opposed {
            return a.context.is_empty() || b.context.is_empty() || sim >= OPPOSED_CONTEXT_MIN;
        }
        return !a.context.is_empty() && !b.context.is_empty() && sim >= SAME_CONTEXT_MIN;
    }

    let (Some(pa), Some(pb)) = (predicate_of(a_text), predicate_of(b_text)) else {
        return false;
    };
    let sa = without(&a.context, &pa.pred);
    let sb = without(&b.context, &pb.pred);
    if sa.is_empty() || sb.is_empty() || jaccard(&sa, &sb) < SAME_CONTEXT_MIN {
        return false;
    }
    if pa.pred == pb.pred {
        return pa.negated != pb.negated;
    }
    antonym_of(&pa.pred, &pb.pred) && pa.negated == pb.negated
}

/// A short topic label shared by two statements.
pub fn topic_label(a_text: &str, b_text: &str) -> Option<String> {
    let b = parse_statement(b_text).context;
    parse_statement(a_text)
        .context
        .iter()
        .find(|t| b.contains(t))
        .cloned()
}

fn info_tokens(text: &str) -> OrderedSet {
    tokens_of(text, usize::MAX)
        .into_iter()
        .filter(|t| t.len() >= 2 || t.bytes().any(|b| b.is_ascii_digit()))
        .collect()
}

/// Does `cand` say something `existing` doesn't?
pub fn adds_information(cand: &str, existing: &str) -> bool {
    let c = info_tokens(cand);
    let e = info_tokens(existing);
    let novel: Vec<&String> = c.iter().filter(|t| !e.contains(t)).collect();
    if novel.is_empty() {
        return false;
    }
    if novel.iter().any(|t| t.bytes().any(|b| b.is_ascii_digit())) {
        return true;
    }
    novel.len() as f64 / c.len() as f64 > 1.0 / 3.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choice_conflicts() {
        assert!(contradicts("We use JWT for auth.", "We use sessions for auth."));
        assert!(contradicts("Use Postgres instead of MySQL.", "Use MySQL."));
        assert!(!contradicts("We use pnpm.", "We use pnpm for installs."));
        assert!(!contradicts("We use Tailwind for styling.", "Deploys go via Vercel on Fridays."));
    }

    #[test]
    fn predicate_conflicts() {
        assert!(contradicts("The staging DB is read-only.", "The staging DB is writable."));
        assert!(contradicts("The staging DB is public.", "The staging DB is not public."));
    }

    #[test]
    fn information() {
        assert!(adds_information("Milestone M9 is done", "Milestone M8 is done"));
        assert!(!adds_information("we use pnpm", "We use pnpm."));
    }
}
