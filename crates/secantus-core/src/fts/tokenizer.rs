//! A version 3 text index's words: a text cut at its delimiters, folded, its
//! stop words left out, stemmed, and rid of its diacritics.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::language::Language;
use super::{snowball, unicode};

/// Which differences a search keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Sensitivity {
    pub case: bool,
    pub diacritics: bool,
}

/// Which terms of a text are read: how a word becomes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Reading {
    pub language: Language,
    pub keep: Sensitivity,
    /// Stop words have a term too, as in a search that reads a document again.
    pub stop_words: bool,
}

impl Reading {
    /// The terms a text index keeps.
    pub fn index(language: Language) -> Reading {
        Reading {
            language,
            keep: Sensitivity::default(),
            stop_words: false,
        }
    }
}

type Known = HashMap<Box<str>, Option<Rc<str>>>;

thread_local! {
    /// The terms of the words this thread read last, `None` for a stop word:
    /// a text repeats its words, and a stemmer costs far more than a look-up.
    static KNOWN: RefCell<HashMap<Reading, Known>> = RefCell::default();
}

/// How many words of a reading a thread remembers, and the longest.
const MOST_KNOWN: usize = 4096;
const LONGEST_KNOWN: usize = 32;

/// Hand `each` the terms of `text`, in the order they stand, until it answers
/// `false`.
pub(super) fn terms(text: &str, reading: Reading, mut each: impl FnMut(Rc<str>) -> bool) {
    let read = |word: &str| {
        term(word, reading.language, reading.keep, reading.stop_words).map(Rc::<str>::from)
    };
    KNOWN.with_borrow_mut(|known| {
        let known = known.entry(reading).or_default();
        for word in text.split(|c| unicode::is_delimiter(c, reading.language)) {
            if word.is_empty() {
                continue;
            }
            let term = if word.len() > LONGEST_KNOWN {
                read(word)
            } else if let Some(term) = known.get(word) {
                term.clone()
            } else {
                let term = read(word);
                if known.len() >= MOST_KNOWN {
                    known.clear();
                }
                known.insert(word.into(), term.clone());
                term
            };
            if term.is_some_and(|term| !each(term)) {
                return;
            }
        }
    });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_read_before_has_the_term_it_had() {
        let words: Vec<String> = (0..3 * MOST_KNOWN)
            .flat_map(|n| {
                let one = format!("Running{}", n % (MOST_KNOWN + 7));
                ["The".into(), one, "caf\u{e9}s".into(), "x".repeat(n % 60)]
            })
            .filter(|w| !w.is_empty())
            .collect();
        let text = words.join(", ");
        for language in [Language::English, Language::French, Language::None] {
            for (stop_words, case) in [(false, false), (true, false), (false, true)] {
                let keep = Sensitivity {
                    case,
                    diacritics: false,
                };
                let read: Vec<String> = words
                    .iter()
                    .filter_map(|w| term(w, language, keep, stop_words))
                    .collect();
                let reading = Reading {
                    language,
                    keep,
                    stop_words,
                };
                let mut kept = Vec::new();
                terms(&text, reading, |term| {
                    kept.push(term.to_string());
                    true
                });
                assert!(kept == read, "{reading:?}");
            }
        }
    }
}
