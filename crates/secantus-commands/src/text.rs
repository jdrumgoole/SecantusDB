//! `$text` in a query: the index it is searched in, and the documents found.
//!
//! The matcher tests a `$text` with the collection's text index beside it
//! (`secantus_core::fts::Clause`), so a command that takes a filter first
//! puts the index into it ([`bind`]). What reads the index is
//! [`find_rows`], for a `$text` that every document found must match.

use bson::{doc, Bson, Document};
use secantus_core::fallback::Fallback;
use secantus_core::fts::{Clause, Language, INDEX_FIELD, SCORE_FIELD, TERM_FIELD};

use crate::storage::{RecordId, Storage, StorageError, TextAsk};

/// The field a document's text score is handed on under.
pub(crate) const SCORE: &str = "__secantus_meta_textScore";

/// mongod's answer where a `$text` query has no index to read.
pub(crate) const NOT_SATISFIED: &str = "failed to use text index to satisfy $text query (if text \
    index is compound, are equality predicates given for all prefix fields?)";
/// The answer where the collection's text index is hidden.
pub(crate) const NEEDS_ONE: &str = "need exactly one text index for $text query";
/// The answer for a `$text` beside a clause of an `$or` that no index reads.
pub(crate) const OR_NOT_INDEXED: &str = "Failed to produce a solution for TEXT under OR - other \
    non-TEXT clauses under OR have to be indexed as well.";

/// Whether a filter holds a `$text`, at the top or under `$and` / `$or` /
/// `$nor`.
pub(crate) fn holds(filter: &Document) -> bool {
    crate::aggregate::filter_has_text(filter)
}

/// The collection's text indexes, as `listIndexes` has them.
pub(crate) fn indexes(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<Vec<Document>, StorageError> {
    Ok(storage
        .list_indexes(db, coll)?
        .into_iter()
        .filter(|spec| {
            spec.get_document("key")
                .is_ok_and(secantus_core::fts::is_text_key)
        })
        .collect())
}

/// This process's mark on a clause [`bind`] wrote, so that one a client
/// sends with the field of the same name is not taken for it.
fn mark() -> i64 {
    static MARK: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *MARK.get_or_init(rand::random)
}

/// The index [`bind`] put into a `$text`'s argument.
fn bound_index(arg: &Document) -> Option<&Document> {
    arg.get_document(INDEX_FIELD)
        .ok()
        .filter(|index| index.get_i64("mark") == Ok(mark()))
}

/// Whether [`bind`] wrote this argument.
pub(crate) fn is_bound(arg: &Document) -> bool {
    bound_index(arg).is_some()
}

/// Put the text index into each `$text` of `filter`, and every option the
/// clause leaves out. `scored`: something will read the score. The filter is
/// left as it is when it holds no `$text`, or there is no text index.
pub(crate) fn bind(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    scored: bool,
) -> Result<Document, StorageError> {
    if !holds(filter) {
        return Ok(filter.clone());
    }
    let found = indexes(storage, db, coll)?;
    let Some(spec) = found
        .iter()
        .find(|s| !s.get_bool("hidden").unwrap_or(false))
        .or(found.first())
    else {
        return Ok(filter.clone());
    };
    let index = doc! {
        "mark": mark(),
        "name": spec.get_str("name").unwrap_or_default(),
        "key": spec.get_document("key").cloned().unwrap_or_default(),
        "options": spec.clone(),
        "scored": scored,
    };
    Ok(bind_with(filter, &index))
}

fn bind_with(filter: &Document, index: &Document) -> Document {
    filter
        .iter()
        .map(|(key, value)| {
            let bound = match (key.as_str(), value) {
                ("$text", Bson::Document(arg)) if !is_bound(arg) => {
                    let default = index
                        .get_document("options")
                        .and_then(|o| o.get_str("default_language"))
                        .unwrap_or("english");
                    let language = arg.get_str("$language").ok().filter(|l| !l.is_empty());
                    let flag = |name: &str| arg.get_bool(name).unwrap_or(false);
                    Bson::Document(doc! {
                        "$search": arg.get_str("$search").unwrap_or_default(),
                        "$language": language.unwrap_or(default),
                        "$caseSensitive": flag("$caseSensitive"),
                        "$diacriticSensitive": flag("$diacriticSensitive"),
                        INDEX_FIELD: index.clone(),
                    })
                }
                ("$and" | "$or" | "$nor", Bson::Array(entries)) => Bson::Array(
                    entries
                        .iter()
                        .map(|entry| match entry {
                            Bson::Document(d) => Bson::Document(bind_with(d, index)),
                            other => other.clone(),
                        })
                        .collect(),
                ),
                _ => value.clone(),
            };
            (key.clone(), bound)
        })
        .collect()
}

/// `value` with no index in any `$text`: as it is shown.
pub(crate) fn unbound(value: &mut Bson) {
    match value {
        Bson::Document(d) => {
            if d.get_document("$text").is_ok_and(is_bound) {
                if let Ok(arg) = d.get_document_mut("$text") {
                    arg.remove(INDEX_FIELD);
                }
            }
            for (_, v) in d.iter_mut() {
                unbound(v);
            }
        }
        Bson::Array(items) => items.iter_mut().for_each(unbound),
        _ => {}
    }
}

/// The first `$text`'s argument in a filter.
pub(crate) fn argument(filter: &Document) -> Option<&Document> {
    filter
        .iter()
        .find_map(|(key, value)| match (key.as_str(), value) {
            ("$text", Bson::Document(arg)) => Some(arg),
            ("$and" | "$or" | "$nor", Bson::Array(entries)) => entries
                .iter()
                .find_map(|entry| argument(entry.as_document()?)),
            _ => None,
        })
}

/// What mongod's parser refuses in a `$text` that has an index to read: its
/// language, and where in the query it stands (measured 8.2.11, 2026-12-28).
pub(crate) fn placed_problem(filter: &Document) -> Option<(i32, String)> {
    fn count(filter: &Document) -> usize {
        filter
            .iter()
            .map(|(key, value)| match (key.as_str(), value) {
                ("$text", _) => 1,
                ("$and" | "$or" | "$nor", Bson::Array(entries)) => entries
                    .iter()
                    .filter_map(Bson::as_document)
                    .map(count)
                    .sum(),
                _ => 0,
            })
            .sum()
    }
    fn under_nor(filter: &Document) -> bool {
        filter.iter().any(|(key, value)| {
            let Bson::Array(entries) = value else {
                return false;
            };
            let mut inner = entries.iter().filter_map(Bson::as_document);
            match key.as_str() {
                "$nor" => inner.any(holds),
                "$and" | "$or" => inner.any(under_nor),
                _ => false,
            }
        })
    }
    if count(filter) > 1 {
        return Some((2, "Too many text expressions".into()));
    }
    if under_nor(filter) {
        return Some((2, "text expression not allowed in nor".into()));
    }
    None
}

/// mongod's refusal of a language there is none of.
pub(crate) fn language_problem(arg: &Document) -> Option<(i32, String)> {
    let name = arg.get_str("$language").ok()?;
    (!name.is_empty() && Language::parse(name).is_none()).then(|| {
        (
            2,
            format!("unsupported language: \"{name}\" for text index version 3"),
        )
    })
}

/// How a `$text` all documents found must match is read: which entries of
/// the index, and what is left to test.
pub(crate) struct Access {
    pub name: String,
    pub key: Document,
    pub unique: bool,
    pub sparse: bool,
    pub partial: Option<Document>,
    /// The key's fields ahead of the text's, each with the predicate that
    /// gives its value.
    pub prefix: Vec<(String, Bson)>,
    /// The predicates on the key's fields past the text's (and a second
    /// equality on one ahead of it), which the entries decide.
    pub on_keys: Vec<Document>,
    /// The rest, tested on the document.
    pub rest: Vec<Document>,
    pub argument: Document,
    pub scored: bool,
}

/// Whether a text index's entries decide a predicate on a field past the
/// text's (measured 8.2.11, 2026-12-29: 39 predicates).
fn keys_decide(pred: &Document) -> bool {
    let Some((op, arg)) = pred.iter().next() else {
        return false;
    };
    let whole = |v: &Bson| !matches!(v, Bson::Null | Bson::Undefined | Bson::Array(_));
    match op.as_str() {
        "$eq" | "$gte" | "$lte" => whole(arg),
        "$gt" | "$lt" => !matches!(arg, Bson::Array(_)),
        "$in" => arg.as_array().is_some_and(|list| list.iter().all(whole)),
        "$regex" | "$type" | "$mod" => true,
        _ => false,
    }
}

/// The access of the `$text` among `parts`, a query's clauses in mongod's
/// form. `Err`: why the planner has none.
pub(crate) fn access(
    parts: &[Document],
    implied: &dyn Fn(&Document) -> bool,
) -> Option<Result<Access, &'static str>> {
    let argument = parts.iter().find_map(|p| p.get_document("$text").ok())?;
    let index = bound_index(argument)?;
    let options = index.get_document("options").ok()?;
    let key = index.get_document("key").ok()?;
    if options.get_bool("hidden").unwrap_or(false) {
        return Some(Err(NEEDS_ONE));
    }
    if options
        .get_document("partialFilterExpression")
        .is_ok_and(|p| !p.is_empty() && !implied(p))
    {
        return Some(Err(NOT_SATISFIED));
    }
    let ahead: Vec<&String> = key.keys().take_while(|k| *k != TERM_FIELD).collect();
    let past: Vec<&String> = key
        .keys()
        .skip_while(|k| *k != SCORE_FIELD)
        .skip(1)
        .collect();
    let mut prefix: Vec<Option<Bson>> = vec![None; ahead.len()];
    let (mut on_keys, mut rest) = (Vec::new(), Vec::new());
    for part in parts {
        if part.contains_key("$text") {
            continue;
        }
        let leaf = part.iter().next().filter(|_| part.len() == 1);
        let Some((field, Bson::Document(pred))) = leaf else {
            rest.push(part.clone());
            continue;
        };
        if let Some(at) = ahead.iter().position(|f| *f == field) {
            match (pred.get("$eq"), &prefix[at]) {
                (Some(value), None) => prefix[at] = Some(value.clone()),
                (Some(_), Some(_)) => on_keys.push(part.clone()),
                (None, _) => rest.push(part.clone()),
            }
        } else if past.contains(&field) && keys_decide(pred) {
            on_keys.push(part.clone());
        } else {
            rest.push(part.clone());
        }
    }
    let Some(prefix) = prefix.into_iter().collect::<Option<Vec<Bson>>>() else {
        return Some(Err(NOT_SATISFIED));
    };
    Some(Ok(Access {
        name: index.get_str("name").unwrap_or_default().to_string(),
        unique: options.get_bool("unique").unwrap_or(false),
        sparse: secantus_core::index_keys::spec_flag(options, "sparse"),
        partial: options
            .get_document("partialFilterExpression")
            .ok()
            .cloned(),
        prefix: ahead.into_iter().cloned().zip(prefix).collect(),
        on_keys,
        rest,
        key: key.clone(),
        argument: argument.clone(),
        scored: index.get_bool("scored").unwrap_or(false),
    }))
}

/// The documents a query's `$text` finds, in the order mongod reads them:
/// term by term when nothing asks for the score, else as they come out of
/// the hash map `TEXT_OR` adds the scores up in.
pub(crate) fn find_rows(
    storage: &dyn Storage,
    ask: &crate::explain::order::Ask,
    access: &Access,
) -> Result<Option<Vec<(RecordId, Vec<u8>)>>, StorageError> {
    let Some(clause) = Clause::read(&access.argument) else {
        return Ok(None);
    };
    let terms: Vec<String> = clause.query.index_terms.iter().cloned().collect();
    let prefix: Vec<Bson> = access.prefix.iter().map(|(_, v)| v.clone()).collect();
    let mut filter: Vec<Bson> = access
        .on_keys
        .iter()
        .chain(&access.rest)
        .cloned()
        .map(Bson::Document)
        .collect();
    if !clause.query.found_is_match() {
        filter.push(Bson::Document(doc! { "$text": access.argument.clone() }));
    }
    let filter = if filter.is_empty() {
        Document::new()
    } else {
        doc! { "$and": filter }
    };
    let filter = crate::explain::stream::expr_last(&filter);
    let max = (ask.limit > 0 && ask.sort.is_none() && !access.scored).then_some(ask.limit as usize);
    let Some(rows) = storage.text_rows(
        ask.db,
        ask.coll,
        &TextAsk {
            index: &access.name,
            prefix: &prefix,
            terms: &terms,
            filter: &filter,
            vars: ask.vars,
            collation: ask.collation,
            max,
        },
    )?
    else {
        return Ok(None);
    };
    let mut rows: Vec<Option<(RecordId, Vec<u8>)>> =
        rows.into_iter().map(|r| Some((r.rid, r.blob))).collect();
    if !access.scored {
        return Ok(Some(rows.into_iter().flatten().collect()));
    }
    // A clustered collection's records have no number to hash: they stay in
    // the order they were met.
    let ids: Option<Vec<i64>> = rows
        .iter()
        .map(|r| r.as_ref().and_then(|(rid, _)| rid.as_long()))
        .collect();
    Ok(Some(match ids {
        Some(ids) => secantus_core::absl_hash::record_id_map_order(&ids)
            .into_iter()
            .filter_map(|at| rows[at].take())
            .collect(),
        None => rows.into_iter().flatten().collect(),
    }))
}

/// A document's score for the `$text` of `filter`, `None` when it has none.
pub(crate) fn score(filter: &Document, doc: &Document) -> Option<f64> {
    Clause::read(argument(filter)?)?.score(doc)
}

/// Whether `v` asks for the text score, which a `$text` also gives as
/// `{$meta: "score"}`.
pub(crate) fn reads_score(v: &Bson) -> bool {
    ["textScore", "score"]
        .iter()
        .any(|kind| crate::agg_meta::mentions(v, kind))
}

/// Read [`SCORE`] where `v` asks for the text score.
pub(crate) fn replace_score(v: &mut Bson) -> bool {
    let text = crate::agg_meta::replace(v, "textScore", SCORE);
    crate::agg_meta::replace(v, "score", SCORE) || text
}

/// `sort` with a sort by the score as one by [`SCORE`], highest first, and
/// whether there is one.
pub(crate) fn sort_by_score(sort: &Document) -> (Document, bool) {
    let mut any = false;
    let sort = sort
        .iter()
        .map(|(field, by)| {
            if matches!(by, Bson::Document(_)) && reads_score(by) {
                any = true;
                (SCORE.to_string(), Bson::Int32(-1))
            } else {
                (field.clone(), by.clone())
            }
        })
        .collect();
    (sort, any)
}

/// Put each document's score into it, under [`SCORE`].
pub(crate) fn attach_scores(filter: &Document, blobs: &mut [Vec<u8>]) -> Result<(), StorageError> {
    for blob in blobs {
        let mut doc = secantus_core::bsondoc::from_bytes(blob)
            .map_err(|e| StorageError::Internal(e.to_string()))?;
        if let Some(score) = score(filter, &doc) {
            doc.insert(SCORE, score);
            *blob = bson::to_vec(&doc).map_err(|e| StorageError::Internal(e.to_string()))?;
        }
    }
    Ok(())
}

/// mongod's refusal of a read of the text score where there is none.
pub(crate) fn no_score() -> Fallback {
    Fallback::mongo(
        40218,
        "query requires text score metadata, but it is not available",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(filter: Document) -> Document {
        bind_with(
            &filter,
            &doc! {
                "mark": mark(), "name": "t", "scored": false,
                "key": {"p": 1, "_fts": "text", "_ftsx": 1, "s": 1},
                "options": {"weights": {"a": 1}, "default_language": "english"},
            },
        )
    }

    #[test]
    fn a_client_cannot_send_the_field_the_index_goes_in() {
        let arg = doc! {"$search": "a", INDEX_FIELD: {"mark": 1_i64}};
        assert!(!is_bound(&arg));
        assert_eq!(
            crate::crud::text_arg_problem(&Bson::Document(arg)),
            Some((2, "extra fields in $text".to_string()))
        );
    }

    #[test]
    fn a_text_clause_needs_a_value_for_each_field_ahead_of_it() {
        let read = |parts: Vec<Document>| access(&parts, &|_| true).unwrap();
        let text = bound(doc! {"$text": {"$search": "a"}});
        assert_eq!(read(vec![text.clone()]).err(), Some(NOT_SATISFIED));
        let gt = doc! {"p": {"$gt": 1}};
        assert_eq!(
            read(vec![gt.clone(), text.clone()]).err(),
            Some(NOT_SATISFIED)
        );
        let eq = doc! {"p": {"$eq": 1}};
        let found = read(vec![
            eq,
            gt.clone(),
            doc! {"s": {"$in": [1, 2]}},
            doc! {"s": {"$eq": Bson::Null}},
            text,
        ])
        .ok()
        .unwrap();
        assert_eq!(found.prefix, vec![("p".to_string(), Bson::Int32(1))]);
        assert_eq!(found.on_keys, vec![doc! {"s": {"$in": [1, 2]}}]);
        assert_eq!(found.rest, vec![gt, doc! {"s": {"$eq": Bson::Null}}]);
    }

    #[test]
    fn a_sort_by_the_score_is_highest_first() {
        assert_eq!(
            sort_by_score(&doc! {"s": {"$meta": "textScore"}, "n": 1}),
            (doc! {SCORE: -1, "n": 1}, true)
        );
        assert_eq!(sort_by_score(&doc! {"n": 1}), (doc! {"n": 1}, false));
    }
}
