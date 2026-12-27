//! Secret redaction, ported from packages/core/src/redact.ts.
//!
//! Runs on every write path BEFORE extraction, embedding or storage, so no
//! credential is ever embedded, indexed or written to disk. The patterns and
//! their order are the Node version's; `\b` is ASCII-only (as in JavaScript)
//! and `\s` is JavaScript's whitespace set.

use crate::js::WS;
use regex::{Captures, Regex};
use std::sync::OnceLock;

struct Patterns {
    private_key: Regex,
    conn_string: Regex,
    bearer: Regex,
    kv_secret: Regex,
    tokens: Vec<(&'static str, Regex)>,
    high_entropy: Regex,
    wordy_piece: Regex,
    wordy_split: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let re = |s: &str| Regex::new(s).expect("redact pattern");
        let b = r"(?-u:\b)";
        Patterns {
            private_key: re(r"(?s)-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP |ENCRYPTED )?PRIVATE KEY-----.*?-----END (?:RSA |EC |DSA |OPENSSH |PGP |ENCRYPTED )?PRIVATE KEY-----"),
            conn_string: re(&format!(
                r"(?i){b}([a-z][a-z0-9+.\-]*://)([^{WS}:/@]+):([^{WS}:/@]+)@"
            )),
            bearer: re(&format!(r"{b}([Bb]earer)[{WS}]+([A-Za-z0-9._\-+/=]{{8,}})")),
            kv_secret: re(&format!(
                r#"(?i){b}([A-Za-z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|PRIVATE[_-]?KEY|API[_-]?KEY|ACCESS[_-]?KEY|CLIENT[_-]?SECRET|AUTH[_-]?KEY)[A-Za-z0-9_]*)[{WS}]*[:=][{WS}]*"?([^{WS}"'\]\[]{{4,}})"?"#
            )),
            tokens: vec![
                ("jwt", re(&format!(r"{b}eyJ[A-Za-z0-9_-]{{6,}}\.[A-Za-z0-9_-]{{6,}}\.[A-Za-z0-9_-]{{6,}}{b}"))),
                ("aws-key", re(&format!(r"{b}(?:AKIA|ASIA|AGPA|AIDA|AROA|ANPA|ANVA|AIPA)[0-9A-Z]{{16}}{b}"))),
                ("github-token", re(&format!(r"{b}gh[pousr]_[A-Za-z0-9]{{20,}}{b}"))),
                ("slack-token", re(&format!(r"{b}xox[baprs]-[A-Za-z0-9-]{{10,}}{b}"))),
                ("google-api-key", re(&format!(r"{b}AIza[0-9A-Za-z_-]{{20,}}{b}"))),
                ("apikey", re(&format!(r"{b}sk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{{16,}}{b}"))),
            ],
            high_entropy: re(&format!(r"{b}[A-Za-z0-9+/_=-]{{40,}}{b}")),
            wordy_piece: re(r"^(?:[A-Za-z0-9]?[a-z0-9]*(?:[A-Z][a-z0-9]+)*|[A-Z0-9]+)$"),
            wordy_split: re(r"[/_+=-]+"),
        }
    })
}

/// Shannon entropy in bits per character (inputs here are ASCII).
fn shannon_per_char(s: &str) -> f64 {
    let mut freq = [0usize; 256];
    let mut n = 0usize;
    for b in s.bytes() {
        freq[b as usize] += 1;
        n += 1;
    }
    if n == 0 {
        return 0.0;
    }
    let mut h = 0.0f64;
    for &c in freq.iter() {
        if c > 0 {
            let p = c as f64 / n as f64;
            h -= p * p.log2();
        }
    }
    h
}

fn looks_like_high_entropy_secret(s: &str) -> bool {
    if s.len() < 40 {
        return false;
    }
    if !s.bytes().any(|b| b.is_ascii_alphabetic()) || !s.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    shannon_per_char(s) >= 4.0
}

fn letter_digit_switches(p: &str) -> usize {
    let b = p.as_bytes();
    (1..b.len())
        .filter(|&i| b[i - 1].is_ascii_digit() != b[i].is_ascii_digit())
        .count()
}

fn is_wordy_piece(p: &str) -> bool {
    p.len() <= 24 && patterns().wordy_piece.is_match(p) && letter_digit_switches(p) <= 4
}

fn is_wordy(s: &str) -> bool {
    let pieces: Vec<&str> = patterns()
        .wordy_split
        .split(s)
        .filter(|x| !x.is_empty())
        .collect();
    pieces.len() >= 2 && pieces.iter().all(|p| is_wordy_piece(p))
}

fn looks_like_secret_segment(seg: &str) -> bool {
    if seg.len() < 20 || is_wordy(seg) || is_wordy_piece(seg) {
        return false;
    }
    if !seg.bytes().any(|b| b.is_ascii_alphabetic()) || !seg.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    shannon_per_char(seg) > 4.0
}

fn redact_generic(m: &str, found: &mut usize) -> String {
    if m.contains('/') {
        let segs: Vec<&str> = m.split('/').collect();
        let non_empty: Vec<&str> = segs.iter().copied().filter(|s| !s.is_empty()).collect();
        let plain = non_empty
            .iter()
            .filter(|s| s.len() < 8 || is_wordy_piece(s) || is_wordy(s))
            .count();
        if plain * 2 >= non_empty.len() {
            return segs
                .iter()
                .map(|s| {
                    if looks_like_secret_segment(s) {
                        *found += 1;
                        "[REDACTED:token]".to_string()
                    } else {
                        (*s).to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
        }
    }
    if !looks_like_high_entropy_secret(m) || is_wordy(m) {
        return m.to_string();
    }
    *found += 1;
    "[REDACTED:token]".to_string()
}

/// The redacted text and how many redactions were made. The secrets
/// themselves are never kept, not even as masked previews.
pub struct Redaction {
    pub text: String,
    pub found: usize,
}

/// Redact secrets from a string. Same order as the Node version: armored
/// blocks and structured forms first, then token shapes, then the generic
/// high-entropy catch-all.
pub fn redact_secrets(input: &str) -> Redaction {
    if input.is_empty() {
        return Redaction { text: String::new(), found: 0 };
    }
    let p = patterns();
    let mut found = 0usize;
    let mut text = p
        .private_key
        .replace_all(input, |_: &Captures| {
            found += 1;
            "[REDACTED:private-key]".to_string()
        })
        .into_owned();
    text = p
        .conn_string
        .replace_all(&text, |c: &Captures| {
            found += 1;
            format!("{}{}:[REDACTED:password]@", &c[1], &c[2])
        })
        .into_owned();
    text = p
        .bearer
        .replace_all(&text, |c: &Captures| {
            found += 1;
            format!("{} [REDACTED:bearer-token]", &c[1])
        })
        .into_owned();
    text = p
        .kv_secret
        .replace_all(&text, |c: &Captures| {
            found += 1;
            format!("{}=[REDACTED:secret]", &c[1])
        })
        .into_owned();
    for (kind, re) in &p.tokens {
        text = re
            .replace_all(&text, |_: &Captures| {
                found += 1;
                format!("[REDACTED:{kind}]")
            })
            .into_owned();
    }
    text = p
        .high_entropy
        .replace_all(&text, |c: &Captures| redact_generic(&c[0], &mut found))
        .into_owned();
    Redaction { text, found }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> String {
        redact_secrets(s).text
    }

    #[test]
    fn structured_forms() {
        assert_eq!(
            r("db is postgres://admin:hunter22@db.local/app"),
            "db is postgres://admin:[REDACTED:password]@db.local/app"
        );
        assert_eq!(
            r("Authorization: Bearer abcdefgh12345678"),
            "Authorization: Bearer [REDACTED:bearer-token]"
        );
        assert_eq!(r("API_KEY=\"abcd1234efgh\""), "API_KEY=[REDACTED:secret]");
        assert_eq!(
            r("key sk-ant-REDACTEDREDACTEDREDACTED1 here"),
            "key [REDACTED:apikey] here"
        );
        assert_eq!(r("aws AKIAABCDEFGHIJKLMNOP x"), "aws [REDACTED:aws-key] x");
    }

    #[test]
    fn ordinary_text_untouched() {
        let s = "we use pnpm, not npm, for the thinktank repo (see packages/core/src/redact.ts)";
        assert_eq!(r(s), s);
        let path = "/Users/me/Documents/GitHub/thinktank/packages/cli/dist/cli.js";
        assert_eq!(r(path), path);
        let sha = "commit 6bac070a1b2c3d4e5f60718293a4b5c6d7e8f901 merged";
        assert_eq!(r(sha), sha);
    }

    #[test]
    fn generic_blob() {
        let blob = "token Zk8QwP3nR7tYb2Lm9Xc4Vd6Hs1Jf5Gq0Wa8Ep3Ru7Ti2Oy";
        assert_eq!(r(blob), "token [REDACTED:token]");
    }
}
