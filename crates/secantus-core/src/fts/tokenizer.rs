//! A version 3 text index's words: a text cut at its delimiters, folded, its
//! stop words left out, stemmed, and rid of its diacritics.

use super::language::Language;
use super::{snowball, unicode};

/// Which differences a search keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sensitivity {
    pub case: bool,
    pub diacritics: bool,
}

/// The terms of `text`, in the order they stand, stop words left out.
pub(super) fn terms(
    text: &str,
    language: Language,
    keep: Sensitivity,
) -> impl Iterator<Item = String> + '_ {
    text.split(move |c| unicode::is_delimiter(c, language))
        .filter(|word| !word.is_empty())
        .filter_map(move |word| term(word, language, keep, false))
}

/// Every term of `text`, its stop words' too: what a search that reads a
/// document again compares with.
pub(super) fn all_terms(
    text: &str,
    language: Language,
    keep: Sensitivity,
) -> impl Iterator<Item = String> + '_ {
    text.split(move |c| unicode::is_delimiter(c, language))
        .filter(|word| !word.is_empty())
        .filter_map(move |word| term(word, language, keep, true))
}

/// The term of one word, `None` for a stop word unless it is asked for.
fn term(word: &str, language: Language, keep: Sensitivity, stop_words: bool) -> Option<String> {
    // A byte-order mark is no part of the word before it is looked up.
    let bare;
    let word = if word.contains('\u{feff}') {
        bare = word.replace('\u{feff}', "");
        if bare.is_empty() {
            return None;
        }
        bare.as_str()
    } else {
        word
    };
    let folded = unicode::fold_str(word, language);
    if !stop_words && language.is_stop_word(&folded) {
        return None;
    }
    let stem = snowball::stem(language, if keep.case { word } else { &folded });
    Some(if keep.diacritics {
        stem
    } else {
        unicode::base_str(&stem)
    })
}
