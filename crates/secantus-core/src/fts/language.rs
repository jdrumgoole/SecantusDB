//! The languages a text index knows (mongod 8.2.11, community build).

use super::stop_words;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    None,
    Danish,
    Dutch,
    English,
    Finnish,
    French,
    German,
    Hungarian,
    Italian,
    Norwegian,
    Portuguese,
    Romanian,
    Russian,
    Spanish,
    Swedish,
    Turkish,
}

const LANGUAGES: &[(&str, Option<&str>, Language)] = &[
    ("none", None, Language::None),
    ("danish", Some("da"), Language::Danish),
    ("dutch", Some("nl"), Language::Dutch),
    ("english", Some("en"), Language::English),
    ("finnish", Some("fi"), Language::Finnish),
    ("french", Some("fr"), Language::French),
    ("german", Some("de"), Language::German),
    ("hungarian", Some("hu"), Language::Hungarian),
    ("italian", Some("it"), Language::Italian),
    ("norwegian", Some("nb"), Language::Norwegian),
    ("portuguese", Some("pt"), Language::Portuguese),
    ("romanian", Some("ro"), Language::Romanian),
    ("russian", Some("ru"), Language::Russian),
    ("spanish", Some("es"), Language::Spanish),
    ("swedish", Some("sv"), Language::Swedish),
    ("turkish", Some("tr"), Language::Turkish),
];

impl Language {
    /// The language a version 2 or 3 index reads `name` as: its name or its
    /// ISO 639-1 code, in any case.
    pub fn parse(name: &str) -> Option<Language> {
        LANGUAGES
            .iter()
            .find(|(full, code, _)| {
                name.eq_ignore_ascii_case(full)
                    || code.is_some_and(|c| name.eq_ignore_ascii_case(c))
            })
            .map(|(_, _, l)| *l)
    }

    /// The language's name.
    pub fn name(self) -> &'static str {
        LANGUAGES
            .iter()
            .find(|(_, _, l)| *l == self)
            .map_or("none", |(full, _, _)| full)
    }

    /// Whether `word` (folded) is a stop word of the language.
    pub fn is_stop_word(self, word: &str) -> bool {
        let words: &[&str] = match self {
            Language::None => return false,
            Language::Danish => stop_words::DANISH,
            Language::Dutch => stop_words::DUTCH,
            Language::English => stop_words::ENGLISH,
            Language::Finnish => stop_words::FINNISH,
            Language::French => stop_words::FRENCH,
            Language::German => stop_words::GERMAN,
            Language::Hungarian => stop_words::HUNGARIAN,
            Language::Italian => stop_words::ITALIAN,
            Language::Norwegian => stop_words::NORWEGIAN,
            Language::Portuguese => stop_words::PORTUGUESE,
            Language::Romanian => stop_words::ROMANIAN,
            Language::Russian => stop_words::RUSSIAN,
            Language::Spanish => stop_words::SPANISH,
            Language::Swedish => stop_words::SWEDISH,
            Language::Turkish => stop_words::TURKISH,
        };
        words.binary_search(&word).is_ok()
    }
}
