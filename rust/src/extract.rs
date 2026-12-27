//! Note handling and heuristic extraction, ported from
//! packages/core/src/extract.ts (the parts the MCP tools and transcript
//! ingest use; the optional LLM extractor is left to the Node version).

use crate::js::{self, len16, WS};
use regex::Regex;
use std::sync::OnceLock;

/// Longest text stored as a single memory by an explicit note save.
pub const NOTE_MAX_CHARS: usize = 2000;

pub const KINDS: [&str; 6] = ["decision", "fact", "preference", "constraint", "state", "code"];

pub fn is_kind(k: &str) -> bool {
    KINDS.contains(&k)
}

struct Patterns {
    decision: Regex,
    preference: Regex,
    constraint: Regex,
    state: Regex,
    filler: Regex,
    filler_phrase: Regex,
    request: Regex,
    code_fence: Regex,
    code_open: Regex,
    code_close: Regex,
    emoji: Regex,
    word: Regex,
    letter_or_number: Regex,
    para_split: Regex,
    dotted: Regex,
}

fn p() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let re = |s: &str| Regex::new(s).expect("extract pattern");
        let b = r"(?-u:\b)";
        Patterns {
            decision: re(&format!(r"(?i){b}(decided|decision|we (?:use|chose|picked|went with|will use|are using)|going with|let's use|switch(?:ed)? to|adopt(?:ed)?|standardi[sz]e on){b}")),
            preference: re(&format!(r"(?i){b}(prefer|favou?r|rather than|like(?:s)? using|tend to){b}")),
            constraint: re(&format!(r"(?i){b}(must|must not|never|always|cannot|can't|do not|don't|required|requirement|need to|has to|only allow|not allowed|forbidden){b}")),
            state: re(&format!(r"(?i){b}(currently|right now|in progress|mid-|working on|wip|todo|blocked on|next step){b}")),
            filler: re(&format!(r"(?i)^(hi|hey|hello|yo|thanks|thank you|thx|ty|ok|okay|k|cool|great|nice|awesome|perfect|sounds good|sure|yes|yeah|yep|no|nope|got it|np|no problem|you're welcome|welcome|good morning|good afternoon|good night|gn|bye|goodbye|see you|cya|cheers|lol|lmao|haha+|hmm+|right|alright|fine|done|ok thanks|ok cool|thanks a lot|much appreciated|please|pls){b}[{WS}!.,]*$")),
            filler_phrase: re(&format!(r"(?i){b}(let me know|feel free|no worries|talk soon|keep me posted|sounds good|thanks a lot|thank you so much|much appreciated|appreciate it|got it,? thanks|will do|on it|my bad|nvm|never ?mind){b}")),
            request: re(&format!(r"(?i)^(change|reduce|increase|give|make|add|remove|delete|fix|create|write|generate|draw|edit|crop|resize|rotate|translate|convert|build|show|tell|find|send|open|close|run|try|redo|regenerate|rephrase|rewrite|summari[sz]e|explain|describe|paraphrase|improve|enhance|update|adjust|set|turn|put|move|copy|paste|upload|download|attach|paint|color|colour){b}")),
            code_fence: re(r"(?s)```.*?```"),
            code_open: re(r"^```[0-9A-Za-z_-]*\n?"),
            code_close: re(r"```$"),
            emoji: re(r"\p{Extended_Pictographic}"),
            word: re(r"[\p{L}\p{N}][\p{L}\p{N}'+#.-]*"),
            letter_or_number: re(r"[\p{L}\p{N}]"),
            para_split: re(&format!(r"\n[{WS}]*\n")),
            dotted: re(r"(?i)^(?:[a-z]\.)+[a-z]$"),
        }
    })
}

fn emoji_count(s: &str) -> usize {
    p().emoji.find_iter(s).count()
}

fn word_count(s: &str) -> usize {
    p().word.find_iter(s).count()
}

/// `s.replace(/[^\p{L}\p{N}]/gu, '').length`.
fn alnum_len16(s: &str) -> usize {
    p().letter_or_number.find_iter(s).map(|m| len16(m.as_str())).sum()
}

fn durable(s: &str) -> bool {
    let p = p();
    p.decision.is_match(s) || p.preference.is_match(s) || p.constraint.is_match(s)
}

/// Should this text be dropped as non-durable noise (chat mode)?
pub fn is_noise(text: &str) -> bool {
    let s = js::trim(text);
    if s.is_empty() {
        return true;
    }
    if alnum_len16(s) < 6 {
        return true;
    }
    let words = word_count(s);
    if emoji_count(s) > 0 && words <= 2 {
        return true;
    }
    if durable(s) {
        return false;
    }
    let p = p();
    if p.filler.is_match(s) {
        return true;
    }
    let n = len16(s);
    if p.filler_phrase.is_match(s) && n < 80 {
        return true;
    }
    if s.ends_with('?') && n < 90 {
        return true;
    }
    if p.request.is_match(s) && n < 160 {
        return true;
    }
    if n < 12 || words < 3 {
        return true;
    }
    false
}

/// Classify a single statement into a memory kind (most specific wins).
pub fn classify(text: &str) -> &'static str {
    let p = p();
    if p.decision.is_match(text) {
        "decision"
    } else if p.constraint.is_match(text) {
        "constraint"
    } else if p.preference.is_match(text) {
        "preference"
    } else if p.state.is_match(text) {
        "state"
    } else {
        "fact"
    }
}

const ABBREVIATIONS: &[&str] = &[
    "e.g", "i.e", "etc", "vs", "cf", "viz", "approx", "incl", "excl", "misc", "resp", "esp", "mr",
    "mrs", "ms", "dr", "prof", "sr", "jr", "st", "mt", "inc", "ltd", "co", "corp", "dept", "univ",
    "al", "jan", "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec",
    "a.m", "p.m", "u.s", "u.k", "u.s.a", "e.u",
];

const NUMERIC_ABBREVIATIONS: &[&str] = &[
    "no", "nos", "vol", "fig", "figs", "eq", "sec", "ch", "p", "pp", "ref",
];

fn is_abbreviation_dot(s: &[char], dot: usize, next: Option<char>) -> bool {
    let mut k = dot;
    while k > 0 && (s[k - 1].is_ascii_alphabetic() || s[k - 1] == '.') {
        k -= 1;
    }
    let word: String = s[k..dot].iter().collect();
    if word.is_empty() {
        return false;
    }
    let lower = word.to_lowercase();
    if ABBREVIATIONS.contains(&lower.as_str()) {
        return true;
    }
    if NUMERIC_ABBREVIATIONS.contains(&lower.as_str()) {
        return next.is_some_and(|c| c.is_ascii_digit());
    }
    p().dotted.is_match(&word) || (word.len() == 1 && word.as_bytes()[0].is_ascii_uppercase())
}

/// Split prose into trimmed sentences (see the Node version for the rules).
pub fn split_sentences(text: &str) -> Vec<String> {
    let collapsed = js::collapse_ws(text);
    let s: Vec<char> = js::trim(&collapsed).chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_code = false;
    let mut i = 0usize;
    let closing = |c: char| matches!(c, '.' | '!' | '?' | '"' | '\'' | '\u{201D}' | '\u{2019}');
    let opener = |c: char| {
        c.is_ascii_uppercase()
            || c.is_ascii_digit()
            || matches!(c, '"' | '\'' | '`' | '\u{201C}' | '\u{2018}')
    };
    while i < s.len() {
        let c = s[i];
        if c == '`' {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if in_code {
            i += 1;
            continue;
        }
        if c == '(' || c == '[' || c == '{' {
            depth += 1;
        } else if c == ')' || c == ']' || c == '}' {
            depth = depth.saturating_sub(1);
        } else if (c == '.' || c == '!' || c == '?') && depth == 0 {
            let mut j = i;
            while j + 1 < s.len() && closing(s[j + 1]) {
                j += 1;
            }
            if s.get(j + 1) != Some(&' ') {
                i += 1;
                continue;
            }
            let next = s.get(j + 2).copied();
            if !next.is_some_and(opener) {
                i += 1;
                continue;
            }
            if c == '.' && j == i && is_abbreviation_dot(&s, i, next) {
                i += 1;
                continue;
            }
            let sentence: String = s[start..=j].iter().collect();
            out.push(js::trim(&sentence).to_string());
            start = j + 2;
            i = j + 2;
            continue;
        }
        i += 1;
    }
    let tail: String = s[start.min(s.len())..].iter().collect();
    out.push(js::trim(&tail).to_string());
    out.retain(|x| !x.is_empty());
    out
}

/// Is an explicit note pure filler ("ok", "thanks!", a lone emoji)?
pub fn is_trivial_note(text: &str) -> bool {
    let s = js::trim(text);
    if alnum_len16(s) < 2 {
        return true;
    }
    if p().filler.is_match(s) {
        return true;
    }
    emoji_count(s) > 0 && word_count(s) <= 2 && !durable(s)
}

fn pack_parts(parts: &[String], sep: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for part in parts {
        if cur.is_empty() {
            cur = part.clone();
        } else if len16(&cur) + len16(sep) + len16(part) <= max {
            cur.push_str(sep);
            cur.push_str(part);
        } else {
            out.push(std::mem::take(&mut cur));
            cur = part.clone();
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Hard-cut an over-long sentence at word boundaries (UTF-16 indices, like
/// the Node version).
fn hard_cut(text: &str, max: usize) -> Vec<String> {
    let u: Vec<u16> = text.encode_utf16().collect();
    let mut out = Vec::new();
    let mut k = 0usize;
    while k < u.len() {
        let mut end = (k + max).min(u.len());
        if end < u.len() {
            // lastIndexOf(' ', end): the last space at an index <= end.
            let from = end.min(u.len() - 1);
            if let Some(sp) = (0..=from).rev().find(|&x| u[x] == b' ' as u16) {
                if (sp as f64) > k as f64 + max as f64 / 2.0 {
                    end = sp;
                }
            }
        }
        let piece = String::from_utf16_lossy(&u[k..end]);
        let t = js::trim(&piece);
        if !t.is_empty() {
            out.push(t.to_string());
        }
        k = end;
    }
    out
}

/// Split a note into chunks of at most `max` UTF-16 units, preferring
/// paragraph, then sentence, then word boundaries.
pub fn chunk_note(text: &str, max: usize) -> Vec<String> {
    let s = js::trim(text);
    if len16(s) <= max {
        return if s.is_empty() { vec![] } else { vec![s.to_string()] };
    }
    let mut para_chunks: Vec<String> = Vec::new();
    for para in p().para_split.split(s) {
        let pt = js::trim(para);
        if pt.is_empty() {
            continue;
        }
        if len16(pt) <= max {
            para_chunks.push(pt.to_string());
            continue;
        }
        let sentences: Vec<String> = split_sentences(pt)
            .into_iter()
            .flat_map(|x| if len16(&x) <= max { vec![x] } else { hard_cut(&x, max) })
            .collect();
        para_chunks.extend(pack_parts(&sentences, " ", max));
    }
    pack_parts(&para_chunks, "\n\n", max)
}

/// One memory candidate: the text to store and its kind.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub text: String,
    pub kind: String,
}

/// Candidates for an explicit note save: the whole note as one memory
/// (chunked only past NOTE_MAX_CHARS), keeping the caller's kind or
/// classifying the note as a whole.
pub fn note_candidates(text: &str, kind: Option<&str>) -> Vec<Candidate> {
    let raw = js::trim(text);
    if raw.is_empty() || is_trivial_note(raw) {
        return vec![];
    }
    chunk_note(raw, NOTE_MAX_CHARS)
        .into_iter()
        .map(|t| {
            let k = kind.map(str::to_string).unwrap_or_else(|| classify(&t).to_string());
            Candidate { text: t, kind: k }
        })
        .collect()
}

/// Rule-based extractor for raw chat turns (transcript ingest): code fences
/// become `code` candidates, each non-noise sentence is classified, noise is
/// dropped.
pub fn chat_candidates(text: &str, kind: Option<&str>) -> Vec<Candidate> {
    let raw = js::trim(text);
    if raw.is_empty() {
        return vec![];
    }
    if let Some(k) = kind {
        if len16(raw) <= 300 && split_sentences(raw).len() <= 1 {
            return if is_noise(raw) {
                vec![]
            } else {
                vec![Candidate { text: raw.to_string(), kind: k.to_string() }]
            };
        }
    }
    let pt = p();
    let mut out = Vec::new();
    for m in pt.code_fence.find_iter(raw) {
        let body = pt.code_open.replace(m.as_str(), "");
        let body = pt.code_close.replace(&body, "");
        let body = js::trim(&body);
        if len16(body) >= 10 {
            out.push(Candidate { text: body.to_string(), kind: "code".into() });
        }
    }
    let prose = pt.code_fence.replace_all(raw, " ");
    let sentences = split_sentences(&prose);
    let single = sentences.len() == 1;
    for sentence in &sentences {
        if is_noise(sentence) {
            continue;
        }
        let k = match kind {
            Some(k) if single => k.to_string(),
            _ => classify(sentence).to_string(),
        };
        out.push(Candidate { text: sentence.clone(), kind: k });
    }
    if out.is_empty() && !is_noise(raw) {
        out.push(Candidate {
            text: raw.to_string(),
            kind: kind.unwrap_or("fact").to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences() {
        assert_eq!(
            split_sentences("We use pnpm. It is fast! Use X (e.g. Y. Z) now."),
            vec!["We use pnpm.", "It is fast!", "Use X (e.g. Y. Z) now."]
        );
        assert_eq!(split_sentences("See Dr. Smith. Then go."), vec!["See Dr. Smith.", "Then go."]);
        assert_eq!(split_sentences("Ref No. 5 is fine. Next."), vec!["Ref No. 5 is fine.", "Next."]);
    }

    #[test]
    fn kinds() {
        assert_eq!(classify("we use JWT, not sessions"), "decision");
        assert_eq!(classify("must support Node 18"), "constraint");
        assert_eq!(classify("prefer pnpm over npm"), "preference");
        assert_eq!(classify("currently mid-refactor of auth"), "state");
        assert_eq!(classify("the staging DB is read-only"), "fact");
    }

    #[test]
    fn trivial_notes() {
        assert!(is_trivial_note("ok"));
        assert!(is_trivial_note("thanks!"));
        assert!(!is_trivial_note("never push to main"));
    }

    #[test]
    fn chunking() {
        let long = "word ".repeat(900);
        let chunks = chunk_note(&long, NOTE_MAX_CHARS);
        assert!(chunks.len() >= 2);
        assert!(chunks.iter().all(|c| len16(c) <= NOTE_MAX_CHARS));
    }
}
