//! Python `re` patterns, read the way Python reads them, for fancy-regex.
//!
//! The brain's patterns are kept as Python compiles them. The two engines
//! differ in how they read characters, so the patterns are translated before
//! they compile:
//!
//! - `\w`, `\s` and `\d` become Python's own classes (`pyclass::WORD`,
//!   `SPACE`, `DIGIT`):
//!   Rust's `\s` misses U+001C..U+001F, Rust's `\w` adds combining marks.
//! - `\b` becomes look-around on Python's `\w`.
//! - `$`: Python's also matches before a final line feed (`(?=\n?\z)`);
//!   Rust's only at the end. `\Z` is Python's end of text (`\z`).
//!
//! Anything else Python-only (backreferences, named groups, `\S`, `\W`,
//! `\D`, `\B`) is refused with a panic at first use, which every test hits: a
//! new construct in the Python patterns fails the build's tests, never
//! silently.

use crate::pyclass::{DIGIT, SPACE, WORD};

/// The pattern for fancy-regex. `dotall` (re.S): `.` matches a line feed too.
pub fn translate(src: &str, dotall: bool) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    if dotall {
        out.push_str("(?s)");
    }
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                let n = *chars.get(i + 1).expect("pattern ends in a backslash");
                match n {
                    'w' => out.push_str(&format!("[{WORD}]")),
                    's' => out.push_str(&format!("[{SPACE}]")),
                    'd' => out.push_str(&format!("[{DIGIT}]")),
                    'b' => out.push_str(&format!("(?:(?<=[{WORD}])(?![{WORD}])|(?<![{WORD}])(?=[{WORD}]))")),
                    'A' => out.push_str("\\A"),
                    'Z' => out.push_str("\\z"),
                    d if d.is_ascii_alphanumeric() => panic!("pattern.rs does not translate \\{d}"),
                    _ => {
                        out.push('\\');
                        out.push(n);
                    }
                }
                i += 2;
            }
            '[' => {
                let (class, next) = class(&chars, i);
                out.push_str(&class);
                i = next;
            }
            '(' if chars.get(i + 1) == Some(&'?') => {
                assert!(
                    chars.get(i + 2) == Some(&':'),
                    "pattern.rs only translates the group (?:...)"
                );
                out.push_str("(?:");
                i += 3;
            }
            '$' => {
                out.push_str("(?=\\n?\\z)");
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// One `[...]` starting at `start`: the translated class and the index after it.
fn class(chars: &[char], start: usize) -> (String, usize) {
    let mut j = start + 1;
    let mut out = String::from("[");
    if chars.get(j) == Some(&'^') {
        out.push('^');
        j += 1;
    }
    if chars.get(j) == Some(&']') {
        out.push_str("\\]");
        j += 1;
    }
    while chars.get(j).is_some_and(|&c| c != ']') {
        let c = chars[j];
        if c == '\\' {
            match *chars.get(j + 1).expect("class ends in a backslash") {
                'w' => out.push_str(WORD),
                's' => out.push_str(SPACE),
                'd' => out.push_str(DIGIT),
                'D' | 'W' | 'S' | 'b' => panic!("pattern.rs does not translate this escape in a class"),
                n => {
                    out.push('\\');
                    out.push(n);
                }
            }
            j += 2;
            continue;
        }
        // Rust reads `[` as a nested class and `&&`, `~~` as set operations.
        if matches!(c, '[' | '&' | '~') {
            out.push('\\');
        }
        out.push(c);
        j += 1;
    }
    assert!(j < chars.len(), "unterminated class");
    out.push(']');
    (out, j + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_classes_and_flags() {
        assert_eq!(translate(r"(?:a|b)\$", false), r"(?:a|b)\$");
        assert_eq!(translate("[^;&|]a.", true), r"(?s)[^;\&|]a.");
        assert_eq!(translate("[]a]$", false), r"[\]a](?=\n?\z)");
    }

    #[test]
    fn classes_are_pythons() {
        let m = |p: &str, t: &str| {
            fancy_regex::Regex::new(&translate(p, false))
                .unwrap()
                .is_match(t)
                .unwrap()
        };
        // Python's \s has U+001C to U+001F and not U+200B.
        assert!(m(r"\A\s\Z", " ") && m(r"\A\s\Z", "\u{1c}") && m(r"\A[\s,]\Z", "\u{3000}"));
        assert!(!m(r"\A\s\Z", "a") && !m(r"\A\s\Z", "\u{200b}"));
        assert!(m(r"\A\w\Z", "\u{e9}") && !m(r"\A\w\Z", "-") && !m(r"\A\w\Z", "\u{301}"));
        assert!(m(r"\A\d\Z", "\u{663}") && !m(r"\A\d\Z", "a"));
    }

    #[test]
    #[should_panic(expected = "does not translate")]
    fn backreferences_are_refused() {
        translate(r"(['])x\1", false);
    }
}
