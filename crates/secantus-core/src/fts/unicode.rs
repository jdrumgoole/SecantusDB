//! What the text index does to a code point: whether it ends a token, how it
//! folds, and what is left of it without its diacritics.

use super::code_points::{BASE, DELIMITERS, DIACRITICS, FOLD};
use super::language::Language;

fn in_ranges(c: u32, ranges: &[(u32, u32)]) -> bool {
    let at = ranges.partition_point(|&(_, last)| last < c);
    ranges.get(at).is_some_and(|&(first, _)| first <= c)
}

fn mapped(c: char, runs: &[(u32, u32, u32, i32)]) -> char {
    let x = c as u32;
    let at = runs.partition_point(|&(_, last, _, _)| last < x);
    match runs.get(at) {
        Some(&(first, _, step, distance)) if first <= x && (x - first).is_multiple_of(step) => {
            char::from_u32(x.wrapping_add_signed(distance)).unwrap_or(c)
        }
        _ => c,
    }
}

/// Whether `c` ends a token in `language`.
pub(super) fn is_delimiter(c: char, language: Language) -> bool {
    match c {
        '\'' => language != Language::English,
        'a'..='z' | 'A'..='Z' | '0'..='9' | '_' => false,
        _ => in_ranges(c as u32, DELIMITERS),
    }
}

/// `c` folded, by Turkish's rules for its two `i`s in Turkish.
pub(super) fn fold(c: char, language: Language) -> char {
    match (c, language) {
        ('I', Language::Turkish) => '\u{131}',
        ('\u{130}', Language::Turkish) => 'i',
        ('A'..='Z', _) => c.to_ascii_lowercase(),
        ('\0'..='\u{7f}', _) => c,
        _ => mapped(c, FOLD),
    }
}

/// `c` without its diacritics; `None` when it is nothing else.
pub(super) fn base(c: char) -> Option<char> {
    if c.is_ascii() {
        return Some(c);
    }
    if in_ranges(c as u32, DIACRITICS) {
        return None;
    }
    Some(mapped(c, BASE))
}

/// `text` folded.
pub(super) fn fold_str(text: &str, language: Language) -> String {
    text.chars().map(|c| fold(c, language)).collect()
}

/// `text` without its diacritics.
pub(super) fn base_str(text: &str) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    text.chars().filter_map(base).collect()
}
