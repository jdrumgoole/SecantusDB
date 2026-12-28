//! The Snowball stemmers mongod 8.2.11 links, as Rust.
//!
//! mongod's copy of libstemmer is an old one. Of the Snowball revisions built
//! and compared over ~700,000 words (each language's own vocabulary file, a
//! word a document, against the keys the server wrote), the ones up to 2013
//! answer as mongod does on every word, Hungarian's `\u{151}` and `\u{171}`
//! read as Latin-1 included; 2014's differs in Hungarian, 2.0's in six
//! languages. The algorithms here are that revision's (`9ca4b70`,
//! 2009-12-11), compiled to Rust by the Snowball 2.2.0 compiler, with its
//! runtime (`env.rs`, `among.rs`). Licence: `LICENSE` in this directory
//! (3-clause BSD). Do not edit the generated files.
#![allow(clippy::all, dead_code, unused_imports)]
#![allow(
    non_upper_case_globals,
    non_snake_case,
    unused_variables,
    unused_mut,
    unused_parens
)]

mod among;
mod danish;
mod dutch;
mod english;
mod env;
mod finnish;
mod french;
mod german;
mod hungarian;
mod italian;
mod norwegian;
mod portuguese;
mod romanian;
mod russian;
mod spanish;
mod swedish;
mod turkish;

use super::language::Language;

/// `word`'s stem in `language`; the word itself for `Language::None`.
pub(super) fn stem(language: Language, word: &str) -> String {
    let run = match language {
        Language::None => return word.to_string(),
        Language::Danish => danish::stem,
        Language::Dutch => dutch::stem,
        Language::English => english::stem,
        Language::Finnish => finnish::stem,
        Language::French => french::stem,
        Language::German => german::stem,
        Language::Hungarian => hungarian::stem,
        Language::Italian => italian::stem,
        Language::Norwegian => norwegian::stem,
        Language::Portuguese => portuguese::stem,
        Language::Romanian => romanian::stem,
        Language::Russian => russian::stem,
        Language::Spanish => spanish::stem,
        Language::Swedish => swedish::stem,
        Language::Turkish => turkish::stem,
    };
    let mut env = env::SnowballEnv::create(word);
    run(&mut env);
    env.get_current().into_owned()
}
