//! `$text` in a query: the index it is searched in, and the documents found.
//!
//! The matcher tests a `$text` with the collection's text index beside it
//! (`secantus_core::fts::Clause`), so a command that takes a filter first
//! puts the index into it ([`bind`]). What reads the index is
//! `explain::text`, along the access [`access`] makes of it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};

use bson::{doc, Bson, Document};

use secantus_core::fts::{Clause, Language, INDEX_FIELD, SCORE_FIELD, TERM_FIELD};

use crate::storage::{Storage, StorageError};
use secantus_core::collation::Collation;
use secantus_core::vars::Vars;

/// The field a document's text score is handed on under.
pub(crate) const SCORE: &str = "__secantus_meta_textScore";

/// mongod's answer where a `$text` query has no index to read.
pub(crate) const NOT_SATISFIED: &str = "failed to use text index to satisfy $text query (if text \
    index is compound, are equality predicates given for all prefix fields?)";
/// The answer where the collection's text index is hidden.
pub(crate) const NEEDS_ONE: &str = "need exactly one text index for $text query";
/// What mongod says of any other search beside a clause no index answers: one
/// in an `$and` in an `$or`, or in an `$or` beside other clauses (measured
/// 8.2.11, 2026-12-29).
pub(crate) const NO_SOLUTIONS: &str = "No query solutions";

/// The answer for a `$text` beside a clause of an `$or` that no index reads.
pub(crate) const OR_NOT_INDEXED: &str = "Failed to produce a solution for TEXT under OR - other \
    non-TEXT clauses under OR have to be indexed as well.";

/// Whether a filter holds a `$text`, at the top or under `$and` / `$or` /
/// `$nor`.
pub(crate) fn holds(filter: &Document) -> bool {
    crate::aggregate::filter_has_text(filter)
}

thread_local! {
    /// The name of a collection that is not there and is taken to have a
    /// text index (`explain`'s check of a command over no documents).
    static DRY: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// While this lives, `coll` is taken to have a text index.
pub(crate) struct DryIndex(Option<&'static str>);

pub(crate) fn dry_index(coll: Option<&'static str>) -> DryIndex {
    DryIndex(DRY.with(|d| d.replace(coll)))
}

impl Drop for DryIndex {
    fn drop(&mut self) {
        DRY.with(|d| d.set(self.0));
    }
}

/// Whether `coll` is taken to have a text index.
pub(crate) fn is_dry(coll: &str) -> bool {
    DRY.with(|d| d.get()) == Some(coll)
}

/// The collection's text indexes, as `listIndexes` has them.
pub(crate) fn indexes(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<Vec<Document>, StorageError> {
    if is_dry(coll) {
        return Ok(vec![doc! {
            "name": "text",
            "key": { TERM_FIELD: "text", SCORE_FIELD: 1 },
            "weights": { "$**": 1 },
        }]);
    }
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

/// Whether the score of `filter`'s `$text` is read.
pub(crate) fn is_scored(filter: &Document) -> bool {
    argument(filter)
        .and_then(bound_index)
        .is_some_and(|index| index.get_bool("scored").unwrap_or(false))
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
    // A `$text` the rest of the query makes no difference of (`{$or: [{$text:
    // ..}, {n: 1}], n: 1}`) is not run.
    if !found.is_empty() {
        if let Some(rest) = crate::explain::text::without_search(filter) {
            return Ok(rest);
        }
    }
    let Some(spec) = found
        .iter()
        .find(|s| !s.get_bool("hidden").unwrap_or(false))
        .or(found.first())
    else {
        return Ok(filter.clone());
    };
    let name = spec.get_str("name").unwrap_or_default();
    let index = doc! {
        "mark": mark(),
        "name": name,
        "multikey": storage.index_is_multikey(db, coll, name),
        "key": spec.get_document("key").cloned().unwrap_or_default(),
        "options": spec.clone(),
        "scored": scored,
        "eq": written_as_eq(filter),
    };
    Ok(bind_with(filter, &index))
}

/// The fields whose first equality is written `{field: {$eq: value}}`, which
/// `explain` prints under `$eq` (measured 8.2.11, 2026-12-29).
fn written_as_eq(filter: &Document) -> Vec<Bson> {
    fn walk(filter: &Document, first: &mut Vec<(String, bool)>) {
        for (key, value) in filter {
            match value {
                Bson::Array(entries) if key == "$and" => entries
                    .iter()
                    .filter_map(Bson::as_document)
                    .for_each(|d| walk(d, first)),
                _ if key.starts_with('$') || first.iter().any(|(k, _)| k == key) => {}
                Bson::Document(d) if d.contains_key("$eq") => first.push((key.clone(), true)),
                Bson::Document(d) if d.keys().next().is_some_and(|k| k.starts_with('$')) => {}
                _ => first.push((key.clone(), false)),
            }
        }
    }
    let mut first = Vec::new();
    walk(filter, &mut first);
    first
        .into_iter()
        .filter_map(|(field, by_eq)| by_eq.then_some(Bson::String(field)))
        .collect()
}

/// The values of the fields ahead of the text's as `explain` prints them.
pub(crate) fn shown_prefix(argument: &Document, prefix: &[(String, Bson)]) -> Document {
    let by_eq = bound_index(argument)
        .and_then(|index| index.get_array("eq").ok())
        .cloned()
        .unwrap_or_default();
    prefix
        .iter()
        .map(|(field, value)| {
            let by_eq = by_eq.iter().any(|f| f.as_str() == Some(field));
            let name = if by_eq { "$eq" } else { field.as_str() };
            (name.to_string(), value.clone())
        })
        .collect()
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

/// A filter as it is shown, with no index in its `$text`.
pub(crate) fn shown(filter: &Document) -> Document {
    if !holds(filter) {
        return filter.clone();
    }
    let mut shown = Bson::Document(filter.clone());
    unbound(&mut shown);
    match shown {
        Bson::Document(d) => d,
        _ => Document::new(),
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

/// What mongod does not take beside a `$text` (measured 8.2.11, 2026-12-28).
pub(crate) fn read_problem(
    filter: &Document,
    hint: Option<&Bson>,
    sort: Option<&Document>,
    tailable: bool,
) -> Option<(i32, String)> {
    if !holds(filter) {
        return None;
    }
    let hinted = hint.is_some_and(|h| !matches!(h, Bson::Document(d) if d.is_empty()));
    let why = if matches!(crate::near::find_near(filter), Ok(Some(_))) {
        "text and geoNear not allowed in same query"
    } else if sort.is_some_and(|s| s.contains_key("$natural")) {
        "text expression not allowed with $natural sort order"
    } else if hinted {
        "text and hint not allowed in same query"
    } else if tailable {
        "text and tailable cursor not allowed in same query"
    } else {
        return None;
    };
    Some((2, why.to_string()))
}

/// How a `$text` all documents found must match is read: which entries of
/// the index, and what is left to test.
pub(crate) struct Access {
    pub name: String,
    pub key: Document,
    pub unique: bool,
    pub sparse: bool,
    pub multikey: bool,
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

/// The value a predicate holds its field equal to: an `$in` of one value,
/// given any number of times, is an equality too (measured 8.2.11,
/// 2026-12-29).
fn equality(pred: &Document) -> Option<&Bson> {
    if let Some(value) = pred.get("$eq") {
        return Some(value);
    }
    match pred.get_array("$in").ok()?.as_slice() {
        [Bson::RegularExpression(_), ..] => None,
        [first, rest @ ..] => rest
            .iter()
            .all(|v| secantus_core::order::cmp(v, first).is_eq())
            .then_some(first),
        [] => None,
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
            match (equality(pred), &prefix[at]) {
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
        multikey: index.get_bool("multikey").unwrap_or(false),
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

/// A document's score for the `$text` of `filter`, `None` when it has none:
/// one that another branch of an `$or` found has none, whatever its words
/// (measured 8.2.11, 2026-12-29).
pub(crate) fn score(
    filter: &Document,
    doc: &Document,
    vars: &Vars,
    collation: Option<&Collation>,
) -> Option<f64> {
    if argument_in_or(filter) && !found_by_text(filter, doc, vars, collation) {
        return None;
    }
    let argument = argument(filter)?;
    known_score(argument, doc).or_else(|| Clause::read(argument)?.score(doc))
}

/// What a search found: its clause's argument, and the score of each document
/// by a hash of its bytes, which alone decide it.
struct Known {
    argument: Document,
    hash: RandomState,
    scores: HashMap<(u64, u64), f64>,
}

thread_local! {
    static KNOWN: RefCell<Option<Known>> = const { RefCell::new(None) };
}

impl Known {
    fn key(&self, blob: &[u8]) -> (u64, u64) {
        (
            self.hash.hash_one((0u8, blob)),
            self.hash.hash_one((1u8, blob)),
        )
    }
}

/// Keep the scores a search for `argument` gave the documents `found`, in
/// place of the last search's: the index holds them, and [`score`] need not
/// read the documents' words again.
pub(crate) fn keep_scores<'a>(
    argument: &Document,
    found: impl ExactSizeIterator<Item = (&'a [u8], f64)>,
) {
    let mut known = Known {
        argument: argument.clone(),
        hash: RandomState::new(),
        scores: HashMap::with_capacity(found.len()),
    };
    for (blob, score) in found {
        let key = known.key(blob);
        known.scores.insert(key, score);
    }
    KNOWN.set(Some(known));
}

fn known_score(argument: &Document, doc: &Document) -> Option<f64> {
    KNOWN.with_borrow(|known| {
        let known = known.as_ref().filter(|k| k.argument == *argument)?;
        let blob = secantus_core::bsondoc::to_vec(doc).ok()?;
        known.scores.get(&known.key(&blob)).copied()
    })
}

/// The scores kept while a command runs, let go when it ends.
pub(crate) struct ScoresScope;

impl Drop for ScoresScope {
    fn drop(&mut self) {
        KNOWN.set(None);
    }
}

/// Whether the `$text` stands inside an `$or`.
/// Whether the query is an `$or` that has a `$text` for a branch.
pub(crate) fn is_or_branch(filter: &Document) -> bool {
    filter.len() == 1
        && filter.get_array("$or").is_ok_and(|branches| {
            branches
                .iter()
                .filter_map(Bson::as_document)
                .any(|b| b.contains_key("$text"))
        })
}

fn argument_in_or(filter: &Document) -> bool {
    filter
        .iter()
        .any(|(key, value)| match (key.as_str(), value) {
            ("$or", Bson::Array(entries)) => entries.iter().any(holds_text),
            ("$and", Bson::Array(entries)) => entries
                .iter()
                .filter_map(Bson::as_document)
                .any(argument_in_or),
            _ => false,
        })
}

/// Whether `doc` matches what stands beside the `$text` of `filter`, in the
/// branch of each `$or` around it.
fn found_by_text(
    filter: &Document,
    doc: &Document,
    vars: &Vars,
    collation: Option<&Collation>,
) -> bool {
    filter
        .iter()
        .all(|(key, value)| match (key.as_str(), value) {
            ("$text", _) => true,
            ("$and" | "$or", Bson::Array(entries)) if entries.iter().any(holds_text) => {
                let mut entries = entries.iter().filter_map(Bson::as_document);
                if key == "$and" {
                    entries.all(|d| found_by_text(d, doc, vars, collation))
                } else {
                    entries.any(|d| holds(d) && found_by_text(d, doc, vars, collation))
                }
            }
            _ => {
                let one = doc! { key.clone(): value.clone() };
                // A clause that fails on the document has failed the read.
                secantus_core::query::matches(doc, &one, vars, collation).unwrap_or(false)
            }
        })
}

fn holds_text(entry: &Bson) -> bool {
    matches!(entry, Bson::Document(d) if holds(d))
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

/// A projection with its expressions' reads of the text score reads of
/// [`SCORE`]; a field that is the score itself is left as it is given.
pub(crate) fn projection_reading_score(spec: &Document) -> Document {
    spec.iter()
        .map(|(field, v)| {
            let mut v = v.clone();
            if secantus_core::projection::meta_spec(&v).is_none() {
                replace_score(&mut v);
            }
            (field.clone(), v)
        })
        .collect()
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

/// Whether a write that finds its document by `_id` leaves its sort unread:
/// mongod's express path parses none (measured 8.2.11, 2026-12-29).
pub(crate) fn sort_unread(sort: &Document, filter: &Document) -> bool {
    sort.values().any(|by| matches!(by, Bson::Document(_))) && crate::explain::is_id_point(filter)
}

/// What mongod refuses of a sort by metadata: one it does not sort by, and
/// one the query does not make (measured 8.2.11, 2026-12-29).
pub(crate) fn sort_problem(sort: &Document, filter: &Document) -> Option<(i32, String)> {
    if !sort.values().any(|by| matches!(by, Bson::Document(_))) {
        return None;
    }
    if let Err(e) = crate::argtypes::require_sort_spec(sort) {
        return Some((e.code, e.errmsg));
    }
    let missing =
        sort.values()
            .find_map(|by| match by.as_document()?.get_str("$meta").ok()? {
                "textScore" if !holds(filter) => Some("text score"),
                "score" if !holds(filter) => Some("score"),
                "geoNearDistance" if !matches!(crate::near::find_near(filter), Ok(Some(_))) => {
                    Some("$geoNear distance")
                }
                _ => None,
            })?;
    Some((
        40218,
        format!("query requires {missing} metadata, but it is not available"),
    ))
}

/// Put a document's score into it, under [`SCORE`].
pub(crate) fn attach_score(
    filter: &Document,
    doc: &mut Document,
    vars: &Vars,
    collation: Option<&Collation>,
) {
    if let Some(score) = score(filter, doc, vars, collation) {
        doc.insert(SCORE, score);
    }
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
