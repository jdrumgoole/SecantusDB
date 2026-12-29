//! A `$text` clause tested on a document: does it match, and with what score.
//!
//! The clause alone does not say: the text index of the collection gives the
//! weights and the languages. Whoever runs a query puts the index into the
//! clause first, under [`INDEX_FIELD`], so that a filter can be tested
//! wherever a filter is.

use std::cell::RefCell;
use std::rc::Rc;

use bson::{Bson, Document};

use super::{Language, Sensitivity, TextQuery, TextSpec};

/// The clause's field that holds the index: `{key, options}`.
pub const INDEX_FIELD: &str = "$_index";

/// A clause and its index, read once for the documents it is tested on.
pub struct Clause {
    pub spec: TextSpec,
    pub query: TextQuery,
}

thread_local! {
    /// The last clause read on this thread.
    static LAST: RefCell<Option<(Document, Rc<Clause>)>> = const { RefCell::new(None) };
}

impl Clause {
    /// The clause of `$text`'s argument. `None` when it holds no index, or a
    /// language there is none of.
    pub fn read(arg: &Document) -> Option<Rc<Clause>> {
        LAST.with(|last| {
            if let Some((held, clause)) = &*last.borrow() {
                if held == arg {
                    return Some(clause.clone());
                }
            }
            let index = arg.get_document(INDEX_FIELD).ok()?;
            let spec = TextSpec::parse(
                index.get_document("key").ok()?,
                index.get_document("options").ok()?,
            )?;
            let language = match arg.get_str("$language") {
                Ok(name) if !name.is_empty() => Language::parse(name)?,
                _ => spec.default_language(),
            };
            let flag = |name: &str| arg.get_bool(name).unwrap_or(false);
            let query = TextQuery::parse(
                arg.get_str("$search").ok()?,
                language,
                Sensitivity {
                    case: flag("$caseSensitive"),
                    diacritics: flag("$diacriticSensitive"),
                },
            );
            let clause = Rc::new(Clause { spec, query });
            *last.borrow_mut() = Some((arg.clone(), clause.clone()));
            Some(clause)
        })
    }

    /// The document's score, `None` when it does not match: the sum of its
    /// scores for the terms looked up, in their order.
    pub fn score(&self, doc: &Document) -> Option<f64> {
        let wanted = &self.query.index_terms;
        let held = self.spec.scores_of(doc, Some(wanted)).ok()?;
        let mut score = None;
        for term in wanted {
            if let Some(s) = held.get(term) {
                score = Some(score.unwrap_or(0.0) + s);
            }
        }
        score.filter(|_| self.query.matches(doc, &self.spec).unwrap_or(false))
    }
}

/// Whether `doc` matches a `$text` whose argument is `arg`. `None` when the
/// argument holds no index.
pub fn matches(doc: &Document, arg: &Bson) -> Option<bool> {
    let clause = Clause::read(arg.as_document()?)?;
    let found = clause.query.matches(doc, &clause.spec).unwrap_or(false)
        && clause.query.finds(doc, &clause.spec).unwrap_or(false);
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn arg(search: &str) -> Document {
        doc! {
            "$search": search,
            INDEX_FIELD: {
                "key": {"_fts": "text", "_ftsx": 1},
                "options": {"weights": {"a": 1, "b": 10}},
            },
        }
    }

    #[test]
    fn a_clause_scores_a_document_as_mongod_does() {
        let score = |search: &str, d: Document| Clause::read(&arg(search)).unwrap().score(&d);
        // Measured 8.2.11 (2026-12-28).
        assert_eq!(score("coffee", doc! {"a": "Coffee"}), Some(1.0));
        assert_eq!(score("tea", doc! {"a": "tea"}), Some(1.1));
        assert_eq!(score("coffee", doc! {"a": "coffee shop"}), Some(0.75));
        assert_eq!(score("coffee", doc! {"b": "coffee shop"}), Some(7.5));
        assert_eq!(score("coffee -shop", doc! {"a": "coffee shop"}), None);
        assert_eq!(score("\"shop coffee\"", doc! {"a": "coffee shop"}), None);
        assert_eq!(score("the", doc! {"a": "the"}), None);
    }

    #[test]
    fn a_clause_with_no_index_is_not_read() {
        assert_eq!(
            matches(&doc! {}, &Bson::Document(doc! {"$search": "a"})),
            None
        );
    }
}
