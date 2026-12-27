//! Small helpers that reproduce JavaScript string semantics.
//!
//! The Node version measures and cuts text in UTF-16 code units (`.length`,
//! `.slice`), trims with JavaScript's whitespace set and matches `\s` with
//! that same set. Output text must match the Node version byte for byte, so
//! the Rust port goes through these helpers wherever the Node code does.

/// JavaScript's `\s` / `trim()` whitespace set (WhiteSpace + LineTerminator).
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{0B}'
            | '\u{0C}'
            | '\r'
            | ' '
            | '\u{A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// The same set as a regex character-class body, for building patterns that
/// mean what JavaScript's `\s` means.
pub const WS: &str = r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";

/// `s.length` in JavaScript.
pub fn len16(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `s.trim()`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// `s.trimEnd()`.
pub fn trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_space)
}

/// `s.trimStart()`.
pub fn trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_space)
}

/// Byte offset of UTF-16 index `idx` (clamped to the string). An index that
/// falls inside a surrogate pair rounds down, where JavaScript would leave a
/// lone surrogate.
pub fn byte_at16(s: &str, idx: usize) -> usize {
    let mut units = 0usize;
    for (b, c) in s.char_indices() {
        let n = c.len_utf16();
        if units + n > idx {
            return b;
        }
        units += n;
    }
    s.len()
}

/// `s.slice(start, end)` with UTF-16 indices (non-negative, clamped).
pub fn slice16(s: &str, start: usize, end: usize) -> &str {
    let a = byte_at16(s, start);
    let b = byte_at16(s, end.max(start));
    &s[a..b]
}

/// `s.replace(/\s+/g, ' ')`.
pub fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if is_js_space(c) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    out
}

/// `Math.ceil(text.length / 4)`.
pub fn estimate_tokens(text: &str) -> usize {
    len16(text).div_ceil(4)
}

/// Milliseconds since the Unix epoch, like `Date.now()`.
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// An insertion-ordered set of strings, like a JavaScript `Set` (the sets
/// here hold a handful of tokens, so a vector is fastest).
#[derive(Default, Clone, Debug)]
pub struct OrderedSet {
    items: Vec<String>,
}

impl OrderedSet {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }
    pub fn insert(&mut self, s: String) {
        if !self.contains(&s) {
            self.items.push(s);
        }
    }
    pub fn contains(&self, s: &str) -> bool {
        self.items.iter().any(|x| x == s)
    }
    pub fn remove(&mut self, s: &str) {
        self.items.retain(|x| x != s);
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.items.iter()
    }
}

impl FromIterator<String> for OrderedSet {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        let mut s = OrderedSet::new();
        for x in iter {
            s.insert(x);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_lengths_and_slices() {
        assert_eq!(len16("abc"), 3);
        assert_eq!(len16("a😀b"), 4);
        assert_eq!(slice16("a😀b", 0, 3), "a😀");
        assert_eq!(slice16("a😀b", 0, 2), "a");
        assert_eq!(slice16("héllo", 1, 3), "él");
    }

    #[test]
    fn js_whitespace() {
        assert_eq!(trim("\u{FEFF} x \u{3000}"), "x");
        assert_eq!(collapse_ws("a \n\t b"), "a b");
        assert!(!is_js_space('\u{85}'));
        assert_eq!(estimate_tokens("abcde"), 2);
    }
}
