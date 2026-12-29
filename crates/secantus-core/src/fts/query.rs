//! A `$text`'s search string: the words, the words to leave out, and the
//! phrases of both.

use std::collections::BTreeSet;

use bson::Document;

use super::language::Language;
use super::spec::{KeyProblem, TextSpec};
use super::tokenizer::{terms, Reading, Sensitivity};
use super::unicode;

/// A search string read in a language.
#[derive(Clone, Debug, PartialEq)]
pub struct TextQuery {
    pub language: Language,
    pub keep: Sensitivity,
    /// The terms looked up in the index, which keeps neither case nor
    /// diacritics: one a range of it is read for.
    pub index_terms: BTreeSet<String>,
    /// The terms searched for.
    pub terms: BTreeSet<String>,
    pub negated_terms: BTreeSet<String>,
    pub phrases: Vec<String>,
    pub negated_phrases: Vec<String>,
}

impl TextQuery {
    pub fn parse(search: &str, language: Language, keep: Sensitivity) -> TextQuery {
        let sentence = Sentences::of(search);
        // mongod reads each list of words up to its first NUL.
        let set = |text: &str, keep| {
            let text = text.split('\0').next().unwrap_or_default();
            let reading = Reading {
                language,
                keep,
                stop_words: false,
            };
            let mut set = BTreeSet::new();
            terms(text, reading, |term| {
                set.insert(term.to_string());
                true
            });
            set
        };
        TextQuery {
            language,
            keep,
            index_terms: set(&sentence.words, Sensitivity::default()),
            terms: set(&sentence.words, keep),
            negated_terms: set(&sentence.negated_words, keep),
            phrases: sentence.phrases,
            negated_phrases: sentence.negated_phrases,
        }
    }

    /// Whether every document one of whose terms the index found is a match,
    /// with nothing to look for in it.
    pub fn found_is_match(&self) -> bool {
        self.keep == Sensitivity::default()
            && self.negated_terms.is_empty()
            && self.phrases.is_empty()
            && self.negated_phrases.is_empty()
    }

    /// Whether a document one of whose terms the index found is a match: a
    /// search that keeps case or diacritics looks for its terms again, none
    /// of the words to leave out may stand in it, every phrase must and no
    /// negated one may.
    pub fn matches(&self, doc: &Document, spec: &TextSpec) -> Result<bool, KeyProblem> {
        if self.found_is_match() {
            return Ok(true);
        }
        let looks_again = self.keep != Sensitivity::default();
        let strings = spec.strings(doc)?;
        let any_term = |wanted: &BTreeSet<String>| {
            any_of(&strings, wanted, |language| Reading {
                language,
                keep: self.keep,
                stop_words: true,
            })
        };
        if looks_again && !any_term(&self.terms) {
            return Ok(false);
        }
        if !self.negated_terms.is_empty() && any_term(&self.negated_terms) {
            return Ok(false);
        }
        let holds = |phrase: &String| {
            strings
                .iter()
                .any(|(text, language)| self.phrase_in(text, *language, phrase))
        };
        Ok(self.phrases.iter().all(holds) && !self.negated_phrases.iter().any(holds))
    }

    /// Whether the index holds a key of `doc` for a term looked up.
    pub(super) fn finds(&self, doc: &Document, spec: &TextSpec) -> Result<bool, KeyProblem> {
        Ok(any_of(
            &spec.strings(doc)?,
            &self.index_terms,
            Reading::index,
        ))
    }

    /// Whether `phrase` stands in `text` as it is, whatever is around it.
    fn phrase_in(&self, text: &str, language: Language, phrase: &str) -> bool {
        let read = |s: &str| {
            // mongod folds a Turkish document whether or not the search
            // keeps case (measured 8.2.11).
            let folded = if self.keep.case && language != Language::Turkish {
                s.to_string()
            } else {
                unicode::fold_str(s, language)
            };
            if self.keep.diacritics {
                folded
            } else {
                unicode::base_str(&folded)
            }
        };
        read(text).contains(&read(phrase))
    }
}

/// Whether one of `strings`, read as `reading` says, has a term of `wanted`.
fn any_of(
    strings: &[(&str, Language)],
    wanted: &BTreeSet<String>,
    reading: impl Fn(Language) -> Reading,
) -> bool {
    strings.iter().any(|(text, language)| {
        let mut any = false;
        terms(text, reading(*language), |term| {
            any = wanted.contains(&*term);
            !any
        });
        any
    })
}

/// The white space a search string is cut at. A tab is not: mongod reads
/// `foo\t-bar` as two words wanted (measured 8.2.11).
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// A search string cut into what it asks for.
#[derive(Default)]
struct Sentences {
    words: String,
    negated_words: String,
    phrases: Vec<String>,
    negated_phrases: Vec<String>,
}

impl Sentences {
    fn of(search: &str) -> Sentences {
        let mut out = Sentences::default();
        let mut negated = false;
        // Where the open quotation started, past its mark.
        let mut quoted: Option<usize> = None;
        let mut after_space = true;
        let bytes = search.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            match bytes[at] {
                b if is_space(b) => {
                    after_space = true;
                    at += 1;
                    continue;
                }
                b'-' => {
                    if quoted.is_none() && after_space {
                        negated = true;
                    }
                    at += 1;
                }
                b'"' => {
                    match quoted.take() {
                        Some(from) => {
                            let phrase = search[from..at].to_string();
                            if negated {
                                out.negated_phrases.push(phrase);
                            } else {
                                out.phrases.push(phrase);
                            }
                        }
                        None => {
                            if after_space {
                                negated = false;
                            }
                            quoted = Some(at + 1);
                        }
                    }
                    at += 1;
                }
                _ => {
                    let end = bytes[at..]
                        .iter()
                        .position(|&b| is_space(b) || matches!(b, b'-' | b'"'))
                        .map_or(bytes.len(), |n| at + n);
                    let word = &search[at..end];
                    if quoted.is_none() && after_space {
                        negated = false;
                    }
                    if !negated {
                        out.words.push_str(word);
                        out.words.push(' ');
                    } else if quoted.is_none() {
                        out.negated_words.push_str(word);
                        out.negated_words.push(' ');
                    }
                    at = end;
                }
            }
            after_space = false;
        }
        out
    }
}
