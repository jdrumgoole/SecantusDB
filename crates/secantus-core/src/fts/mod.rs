//! Full-text search as mongod 8.2.11 does it: what a text index (version 3)
//! holds for a document, and how a `$text` reads its search string.
//!
//! Written from the server's behaviour, measured by running it: the keys it
//! writes into its index tables, the parse `explain` prints, the scores it
//! answers. `tools/probes/text_search.py` compares the two servers.

mod clause;
mod code_points;
mod index_key;
mod language;
mod query;
mod snowball;
mod spec;
mod stop_words;
mod tokenizer;
mod unicode;

pub use clause::{matches, Clause, INDEX_FIELD};
pub use index_key::key_term;
pub use language::Language;
pub use query::TextQuery;
pub use spec::{is_text_key, KeyProblem, TextSpec, SCORE_FIELD, TERM_FIELD, WILDCARD};
pub use tokenizer::Sensitivity;
