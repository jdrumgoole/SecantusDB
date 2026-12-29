//! A pipeline that begins with a `$vectorSearch`: its read, and the score
//! each document carries through the stages behind it. And the read of a
//! `$listSearchIndexes`.
//!
//! mongod 8.2.11 checks a little of the stage itself and hands the rest to
//! `mongot`, the process that keeps the search indexes. What mongod does was
//! measured with a stand-in for that process (2026-12-29); what `mongot`
//! does is taken from MongoDB's documentation, and is this module's
//! [`Search`].

use bson::{doc, Bson, Document};
use secantus_core::query::bson_type_name;

use crate::agg_meta::mentions;
use crate::search_index::{failed, Vectors};
use crate::storage::{Storage, VectorField, VectorQuery, VectorSimilarity};
use crate::text_pipeline::{err, stage, TextRead, REPLACES};
use crate::util::command_error;
use crate::CommandError;

/// The field a document's score is handed to the pipeline under.
pub(crate) const SCORE: &str = secantus_core::aggregate::SEARCH_SCORE;

pub(crate) const STAGE: &str = "$vectorSearch";
pub(crate) const LIST_STAGE: &str = "$listSearchIndexes";

/// The stages that end the score: they make documents of their own
/// (measured 8.2.11, 2026-12-29; a `$redact` hands it on).
const ENDS: &[&str] = &[
    "$group",
    "$bucket",
    "$bucketAuto",
    "$sortByCount",
    "$count",
    "$facet",
];

/// The most candidates, and so results, a search considers.
const MOST_CANDIDATES: i64 = 10_000;

fn number(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(n) => Some(f64::from(*n)),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(n) => Some(*n),
        Bson::Decimal128(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

/// Whether a pipeline's first stage is a `$vectorSearch`.
pub(crate) fn leads(pipeline: &[Bson]) -> bool {
    matches!(pipeline.first().and_then(stage), Some((STAGE, _)))
}

/// Whether a pipeline's first stage reads search indexes, which belong to
/// the name the command gives, a view's too.
pub(crate) fn searches(pipeline: &[Bson]) -> bool {
    matches!(
        pipeline.first().and_then(stage),
        Some((STAGE | LIST_STAGE, _))
    )
}

/// Whether the score a `$vectorSearch` set is in reach of the stage behind
/// `pipeline`.
pub(crate) fn scores(pipeline: &[Bson]) -> bool {
    leads(pipeline)
        && !pipeline
            .iter()
            .filter_map(stage)
            .any(|(name, _)| ENDS.contains(&name))
}

/// What mongod refuses of a `$vectorSearch` or `$listSearchIndexes` as it
/// parses the stage.
pub(crate) fn stage_problem(name: &str, spec: &Bson) -> Result<(), CommandError> {
    if name == LIST_STAGE {
        return crate::search_index::ListSpec::parse(spec).map(drop);
    }
    let spec = match spec {
        Bson::Document(d) => d,
        Bson::Array(_) => {
            return Err(err(
                9,
                format!("{name} value must be an object. Found: array"),
            ))
        }
        _ => {
            return Err(err(
                10065,
                format!("invalid parameter: expected an object ({name})"),
            ))
        }
    };
    for (key, value) in spec {
        match (key.as_str(), value) {
            ("limit", v) => match number(v) {
                None => {
                    return Err(err(
                        8575100,
                        "Expected limit field to be a number in $vectorSearch",
                    ))
                }
                Some(n) if n.is_nan() || n.trunc() <= 0.0 => {
                    return Err(err(7912700, "Expected limit to be positive"))
                }
                Some(_) => {}
            },
            ("filter", Bson::Document(filter)) => filter_problem(filter)?,
            ("filter", Bson::Array(_)) => {}
            ("filter", _) => {
                return Err(err(10065, "invalid parameter: expected an object (filter)"))
            }
            _ => {}
        }
    }
    Ok(())
}

/// [`stage_problem`] of the stages of `pipeline` and of the pipelines in
/// them, and a search in one of those that is not first.
pub(crate) fn problems(pipeline: &[Bson]) -> Result<(), CommandError> {
    for s in pipeline {
        if let Some((name @ (STAGE | LIST_STAGE), spec)) = stage(s) {
            stage_problem(name, spec)?;
        }
        for (_, inner, _) in crate::aggregate::sub_pipelines(s) {
            problems(inner)?;
            if let Some((name, _)) = inner.iter().skip(1).filter_map(stage).find(is_search) {
                return Err(err(
                    40602,
                    format!("{name} is only valid as the first stage in a pipeline"),
                ));
            }
        }
    }
    Ok(())
}

fn is_search((name, _): &(&str, &Bson)) -> bool {
    matches!(*name, STAGE | LIST_STAGE)
}

/// The first search in `pipeline` or in the pipelines its stages hold.
fn holds_search(pipeline: &[Bson]) -> Option<&str> {
    pipeline.iter().find_map(|s| {
        let own = stage(s).filter(is_search).map(|(name, _)| name);
        own.or_else(|| {
            crate::aggregate::sub_pipelines(s)
                .into_iter()
                .find_map(|(_, inner, _)| holds_search(inner))
        })
    })
}

/// mongod's refusal of a search under any read concern but `local`.
pub(crate) fn read_concern_problem(command: &Document, pipeline: &[Bson]) -> Option<CommandError> {
    let level = command
        .get_document("readConcern")
        .ok()?
        .get_str("level")
        .ok()
        .filter(|level| *level != "local")?;
    let name = holds_search(pipeline)?;
    Some(err(
        72,
        format!(
            "Command aggregate does not support {{ readConcern: {{ level: \"{level}\", \
             provenance: \"clientSupplied\" }} }} :: caused by :: Aggregation stage {name} cannot \
             run with a readConcern other than 'local'. Current readConcern: {level}"
        ),
    ))
}

/// What mongod refuses of a `filter`, which it parses as a query.
fn filter_problem(filter: &Document) -> Result<(), CommandError> {
    // An operator with no place inside a stage's own query.
    fn misplaced(filter: &Document) -> Option<&str> {
        filter.iter().find_map(|(key, v)| match (key.as_str(), v) {
            (name @ ("$text" | "$where"), _) => Some(name),
            ("$and" | "$or" | "$nor", Bson::Array(clauses)) => clauses
                .iter()
                .filter_map(Bson::as_document)
                .find_map(misplaced),
            _ => None,
        })
    }
    if let Some(name) = misplaced(filter) {
        return Err(err(2, format!("{name} is not allowed in this context")));
    }
    match secantus_core::query::parse_refusal(filter) {
        Some((code, message)) => Err(err(code, message)),
        None => Ok(()),
    }
}

/// The operators a `filter` may use on a field.
const FILTER_OPERATORS: &[&str] = &[
    "$eq", "$ne", "$gt", "$gte", "$lt", "$lte", "$in", "$nin", "$exists", "$not",
];

/// What `mongot` refuses of a `filter`: an operator it has not, a value of a
/// type it does not index, and a field that is not indexed as a `filter`.
fn filter_refusal(filter: &Document, indexed: &[String]) -> Option<String> {
    fn value(field: &str, v: &Bson) -> Option<String> {
        let refused = |v: &Bson| {
            !matches!(
                v,
                Bson::Boolean(_)
                    | Bson::DateTime(_)
                    | Bson::ObjectId(_)
                    | Bson::Int32(_)
                    | Bson::Int64(_)
                    | Bson::Double(_)
                    | Bson::String(_)
                    | Bson::Null
            ) && !matches!(v, Bson::Binary(b) if matches!(
                b.subtype,
                bson::spec::BinarySubtype::Uuid
            ))
        };
        refused(v).then(|| {
            format!(
                "\"filter.{field}\" must be a boolean, objectId, number, string, date, uuid, or \
                 null, but it is a {}",
                bson_type_name(v)
            )
        })
    }
    fn operators(field: &str, ops: &Document) -> Option<String> {
        ops.iter().find_map(|(op, v)| match (op.as_str(), v) {
            (op, _) if !FILTER_OPERATORS.contains(&op) => Some(format!(
                "\"filter.{field}\" has an operator that is not supported: {op}"
            )),
            ("$in" | "$nin", Bson::Array(items)) => items.iter().find_map(|v| value(field, v)),
            ("$not", Bson::Document(ops)) => operators(field, ops),
            ("$not", v) => value(field, v),
            ("$exists", _) => None,
            (_, v) => value(field, v),
        })
    }
    filter.iter().find_map(|(key, v)| match (key.as_str(), v) {
        ("$and" | "$or" | "$nor", Bson::Array(clauses)) => clauses
            .iter()
            .filter_map(Bson::as_document)
            .find_map(|c| filter_refusal(c, indexed)),
        (op, _) if op.starts_with('$') => Some(format!(
            "\"filter\" has an operator that is not supported: {op}"
        )),
        (field, v) => {
            let found = match v {
                Bson::Document(ops) if ops.keys().any(|k| k.starts_with('$')) => {
                    operators(field, ops)
                }
                v => value(field, v),
            };
            found.or_else(|| {
                (!indexed.iter().any(|p| p == field))
                    .then(|| format!("Path '{field}' needs to be indexed as filter"))
            })
        }
    })
}

/// A `$vectorSearch` as `mongot` reads it.
struct Search {
    index: String,
    path: String,
    /// The vector, as the payload of a BSON binary vector.
    vector: Vec<u8>,
    limit: usize,
    /// `None` for an exact search.
    candidates: Option<usize>,
    filter: Document,
    stored_source: bool,
}

/// The payload of a query vector: that of a BSON binary vector, or an
/// array's numbers as `float32`s.
fn query_vector(v: &Bson) -> Result<Vec<u8>, String> {
    match v {
        Bson::Binary(b) if b.subtype == bson::spec::BinarySubtype::Vector => {
            let whole = match b.bytes.split_first_chunk() {
                Some(([0x27, 0], v)) => !v.is_empty() && v.len() % 4 == 0,
                Some(([0x03 | 0x10, 0], v)) => !v.is_empty(),
                _ => false,
            };
            if whole {
                Ok(b.bytes.clone())
            } else {
                Err("\"queryVector\" is not a vector of float32, int8 or int1".into())
            }
        }
        Bson::Array(items) if items.is_empty() => Err("\"queryVector\" cannot be empty".into()),
        Bson::Array(items) => {
            let mut out = vec![0x27, 0];
            for (i, item) in items.iter().enumerate() {
                let x = match item {
                    Bson::Double(x) => *x,
                    Bson::Int32(x) => f64::from(*x),
                    Bson::Int64(x) => *x as f64,
                    _ => return Err(format!("\"queryVector[{i}]\" must be a number")),
                } as f32;
                if !x.is_finite() {
                    return Err(format!("\"queryVector[{i}]\" must be a finite number"));
                }
                out.extend_from_slice(&x.to_le_bytes());
            }
            Ok(out)
        }
        _ => Err("\"queryVector\" must be an array of numbers or a binary vector".into()),
    }
}

impl Search {
    fn parse(spec: &Document) -> Result<Search, String> {
        const KNOWN: &[&str] = &[
            "index",
            "path",
            "queryVector",
            "numCandidates",
            "limit",
            "exact",
            "filter",
            "returnStoredSource",
            "explainOptions",
            "searchNodePreference",
        ];
        // What Atlas has and this server has not is refused by its name.
        for name in ["query", "model", "parentFilter", "nestedOptions"] {
            if spec.contains_key(name) {
                return Err(format!(
                    "\"{name}\" of a $vectorSearch is not supported by this server"
                ));
            }
        }
        if let Some(unknown) = spec.keys().find(|k| !KNOWN.contains(&k.as_str())) {
            return Err(format!("unrecognized field \"{unknown}\""));
        }
        let given = |name: &str| spec.get(name).filter(|v| **v != Bson::Null);
        let required = |name: &str| given(name).ok_or_else(|| format!("\"{name}\" is required"));
        let text = |name: &str| match required(name)? {
            Bson::String(s) if s.is_empty() => Err(format!("\"{name}\" cannot be empty")),
            Bson::String(s) => Ok(s.clone()),
            _ => Err(format!("\"{name}\" must be a string")),
        };
        let flag = |name: &str| match given(name) {
            None => Ok(false),
            Some(Bson::Boolean(b)) => Ok(*b),
            Some(_) => Err(format!("\"{name}\" must be a boolean")),
        };
        // mongod hands a number over as a whole one.
        let count = |name: &str, v: &Bson| match number(v).map(f64::trunc) {
            None => Err(format!("\"{name}\" must be a number")),
            Some(n) if (1.0..=2_147_483_647.0).contains(&n) => Ok(n as i64),
            Some(_) => Err(format!("\"{name}\" must be a positive int32")),
        };
        let index = text("index")?;
        let path = text("path")?;
        let vector = query_vector(required("queryVector")?)?;
        let limit = count("limit", required("limit")?)?;
        let asked = given("numCandidates")
            .map(|v| count("numCandidates", v))
            .transpose()?;
        let candidates = match (flag("exact")?, asked) {
            (true, Some(_)) => {
                return Err("\"numCandidates\" must be omitted if \"exact\" is true".into())
            }
            (true, None) => None,
            // The documentation's advice for one that is not given.
            (false, None) => Some((limit * 20).min(MOST_CANDIDATES).max(limit)),
            (false, Some(n)) if n > MOST_CANDIDATES => {
                return Err(format!(
                    "\"numCandidates\" cannot be greater than {MOST_CANDIDATES}"
                ))
            }
            (false, Some(n)) if n < limit => {
                return Err("\"numCandidates\" must be greater than or equal to \"limit\"".into())
            }
            (false, Some(n)) => Some(n),
        };
        let filter = match given("filter") {
            None => Document::new(),
            Some(Bson::Document(d)) => d.clone(),
            Some(_) => return Err("\"filter\" must be a document".into()),
        };
        Ok(Search {
            index,
            path,
            vector,
            limit: limit as usize,
            candidates: candidates.map(|n| n as usize),
            filter,
            stored_source: flag("returnStoredSource")?,
        })
    }

    /// The index it reads, with its definition and the vector field of it,
    /// once the search is one that can be made of them. `None` for an index
    /// that is not there, which finds nothing, as documented.
    fn index(
        &self,
        storage: &dyn Storage,
        db: &str,
        coll: &str,
        ns: &str,
    ) -> Result<Option<(String, Vectors, VectorField)>, CommandError> {
        let refused = |message: String| Err(failed(ns, message));
        let all = storage.search_indexes(db, coll).map_err(command_error)?;
        let Some(index) = all.into_iter().find(|i| i.name == self.index) else {
            return Ok(None);
        };
        let Some(version) = index.serving() else {
            return refused(format!(
                "cannot query vector index {} while in state INITIAL_SYNC",
                self.index
            ));
        };
        let definition = Vectors::parse(&version.definition).map_err(|e| failed(ns, e))?;
        let Some(field) = definition.fields.iter().find(|f| f.path == self.path) else {
            return refused(format!(
                "Path '{}' needs to be indexed as vector",
                self.path
            ));
        };
        let elements = self.vector.len() - 2;
        let dimensions = match self.vector[0] {
            0x27 => elements / 4,
            0x03 => elements,
            _ => (elements * 8).saturating_sub(usize::from(self.vector[1])),
        };
        if dimensions != field.dimensions {
            return refused(format!(
                "vector field is indexed with {} dimensions but queried with {dimensions}",
                field.dimensions
            ));
        }
        use VectorSimilarity::{Cosine, Euclidean};
        if self.vector[0] == 0x10 && field.similarity != Euclidean {
            return refused(format!(
                "Path '{}' is not indexed with euclidean similarity, the only one a vector of \
                 int1 has",
                self.path
            ));
        }
        let zero = |v: &[u8]| match self.vector[0] {
            0x27 => v
                .as_chunks()
                .0
                .iter()
                .all(|c| f32::from_le_bytes(*c) == 0.0),
            _ => v.iter().all(|b| *b == 0),
        };
        if field.similarity == Cosine && zero(&self.vector[2..]) {
            return refused("Cosine similarity cannot be calculated against a zero vector.".into());
        }
        if let Some(why) = filter_refusal(&self.filter, &definition.filters) {
            return refused(why);
        }
        if self.stored_source && definition.stored.is_none() {
            return refused(format!(
                "\"returnStoredSource\" needs \"storedSource\" in the definition of the index {}",
                self.index
            ));
        }
        let field = field.clone();
        Ok(Some((index.id, definition, field)))
    }

    /// The query, as `explain` documents it: an exact search, or one of a
    /// graph.
    fn query(&self, field: &VectorField) -> Document {
        let path = format!("$type:knnVector/{}", self.path);
        match self.candidates {
            None => doc! {
                "type": "ExactVectorSearchQuery",
                "args": {
                    "field": path,
                    "similarityFunction": match field.similarity {
                        VectorSimilarity::Cosine => "cosine",
                        VectorSimilarity::Euclidean => "euclidean",
                        VectorSimilarity::DotProduct => "dotProduct",
                    },
                },
            },
            Some(k) => doc! {
                "type": "WrappedKnnQuery",
                "args": { "query": [
                    {
                        "type": "InstrumentableKnnFloatVectorQuery",
                        "args": { "field": path, "k": k as i64 },
                    },
                    { "type": "DocAndScoreQuery", "args": {} },
                ] },
            },
        }
    }

    /// What it finds in `db.coll`, nearest first, each document with its
    /// score.
    fn run(
        &self,
        storage: &dyn Storage,
        db: &str,
        coll: &str,
        ns: &str,
    ) -> Result<Vec<(Document, f64)>, CommandError> {
        let Some((index, definition, field)) = self.index(storage, db, coll, ns)? else {
            return Ok(Vec::new());
        };
        let found = storage
            .search_vectors(
                db,
                coll,
                &VectorQuery {
                    index: &index,
                    field: &field,
                    vector: &self.vector,
                    candidates: self.candidates,
                    limit: self.limit,
                    filter: &self.filter,
                },
            )
            .map_err(|e| crate::util::read_error_on_namespace(e, "aggregate", ns))?;
        let (rows, scores): (Vec<_>, Vec<_>) = found.into_iter().unzip();
        let mut docs = crate::util::decode_docs(rows)?;
        if let Some(stored) = definition.stored.filter(|_| self.stored_source) {
            docs = stored.of(docs)?;
        }
        Ok(docs.into_iter().zip(scores).collect())
    }
}

/// `stages`, those behind a `$vectorSearch`, less the `$sort`s by its score
/// they begin with, a window's among them: it hands its documents on in that
/// order (measured 8.2.11, 2026-12-29).
pub(crate) fn without_own_sorts(mut stages: &[Bson]) -> &[Bson] {
    let own = |s: &Bson| {
        matches!(stage(s), Some(("$sort" | crate::explain::shape::WINDOW_SORT, Bson::Document(by)))
        if by.len() == 1 && by.values().all(|v| {
            *v == Bson::Document(doc! { "$meta": "vectorSearchScore" })
        }))
    };
    while stages.first().is_some_and(own) {
        stages = &stages[1..];
    }
    stages
}

/// A `$vectorSearch` over `db.coll` as `explain` lists it: the search, with
/// what `mongot` says of it, and the read of the documents it names, which
/// is told of a `$limit` among the stages `after` (measured 8.2.11,
/// 2026-12-29). What `mongot` says is the documentation's `query` and
/// `metadata`.
pub(crate) fn explained(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    spec: &Document,
    after: &[Bson],
) -> Result<Vec<Document>, CommandError> {
    let ns = format!("{db}.{coll}");
    stage_problem(STAGE, &Bson::Document(spec.clone()))?;
    if !storage.collection_exists(db, coll).map_err(command_error)? {
        return Err(err(
            7_828_001,
            format!(
                "A uuid is required for a vector search query, but was missing. Got namespace {ns}"
            ),
        ));
    }
    crate::search_index::view_problem(storage, db, coll)?;
    let search = Search::parse(spec).map_err(|e| failed(&ns, e))?;
    let mut explain = Document::new();
    if let Some((_, _, field)) = search.index(storage, db, coll, &ns)? {
        explain.insert("query", search.query(&field));
        explain.insert("metadata", doc! { "indexName": search.index.clone() });
    }
    let mut listed = spec.clone();
    if let Some(vector) = listed.get_mut("queryVector") {
        *vector = Bson::from("redacted");
    }
    listed.insert("explain", explain);
    let limit = secantus_core::aggregate::limit_for_pushdown(after)
        .map_or(search.limit, |l| l.min(search.limit));
    Ok(vec![
        doc! { STAGE: listed },
        doc! { ID_LOOKUP: {
            "limit": limit as i64,
            "subPipeline": [{ "$match": { "_id": { "$eq": "_id placeholder" } } }],
        } },
    ])
}

/// The stage mongod reads the documents a search names with.
pub(crate) const ID_LOOKUP: &str = "$_internalSearchIdLookup";

/// The field `{$meta: "score"}` is read from behind a `$unionWith`, whose
/// documents may bring the score a `$score` or a fusion set.
const GIVEN: &str = "__secantus_meta_searchGiven";

/// The stages that hand each document on, which mongod moves into both
/// sides of a `$unionWith` in front (measured 8.2.11, 2026-12-29).
pub(crate) const SWAPS_WITH_UNION: &[&str] = &[
    "$match",
    "$project",
    "$addFields",
    "$set",
    "$unset",
    "$replaceRoot",
    "$replaceWith",
    "$_secantusCarry",
    "$unionWith",
];

/// The mark of a document that takes its metadata with it into another.
const HELD: &str = secantus_core::aggregate::HELD;

/// What the documents of a `$unionWith` a stage is run over alone lack.
#[derive(Clone, Copy, Default)]
struct Lacking {
    score: bool,
    /// No search found them, behind which `$geoNear`'s metadata is unset
    /// rather than refused.
    near: bool,
}

/// The pipeline of a `$unionWith`'s `spec`; the stage is given one when it
/// has none.
fn union_pipeline(spec: &mut Bson) -> Option<&mut Vec<Bson>> {
    if let Bson::String(coll) = spec {
        *spec = Bson::Document(doc! { "coll": coll.as_str() });
    }
    let spec = spec.as_document_mut()?;
    if !spec.contains_key("pipeline") {
        spec.insert("pipeline", Vec::<Bson>::new());
    }
    spec.get_array_mut("pipeline").ok()
}

/// Whether the documents `pipeline` ends with have the score of a search or
/// of a stage that sets one. `None`: nothing in it sets one.
fn has_score(pipeline: &[Bson]) -> Option<bool> {
    let searched = leads(pipeline) || crate::text_pipeline::leads(pipeline);
    let mut has = searched.then_some(true);
    for (name, _) in pipeline.iter().filter_map(stage) {
        if ENDS.contains(&name) {
            has = searched.then_some(false);
        } else if crate::hybrid::sets_score(name) || name == "$_secantusSetMetadata" {
            has = Some(true);
        }
    }
    has
}

/// Has each `$unionWith` behind a `$vectorSearch` hand on the score its
/// documents have, where a later stage reads one: the metadata of the
/// documents a sub-pipeline ends with comes with them (measured 8.2.11,
/// 2026-12-29). Before the stages that set a score are desugared. `read`: a
/// stage of the pipeline this one is in reads the score. Whether documents
/// of `pipeline` have one under [`GIVEN`].
pub(crate) fn hand_on_scores(pipeline: &mut [Bson], read: bool) -> bool {
    let led = leads(pipeline);
    let mut given = false;
    for at in 0..pipeline.len() {
        let behind = &pipeline[at + 1..];
        // A score a later stage sets, or an end of it, is what is read.
        let last = has_score(behind).is_none();
        let read = (read && last) || (led && behind.iter().any(|s| mentions(s, "score")));
        let Some(Bson::Document(join)) = pipeline[at]
            .as_document_mut()
            .and_then(|d| d.get_mut("$unionWith"))
        else {
            continue;
        };
        let Ok(sub) = join.get_array_mut("pipeline") else {
            continue;
        };
        let own = has_score(sub);
        let nested = hand_on_scores(sub, read && own.is_none());
        if !read {
            continue;
        }
        let from = match own {
            Some(true) => doc! { "$meta": "score" }.into(),
            None if nested => Bson::from(format!("${GIVEN}")),
            _ => continue,
        };
        sub.push(Bson::Document(doc! { "$set": { GIVEN: from } }));
        given = true;
    }
    given
}

/// `stages` of a pipeline no search leads, where a `$unionWith` may bring
/// documents with a score a later stage reads.
pub(crate) fn united(stages: Vec<Bson>, ns: &str) -> Result<Vec<Bson>, CommandError> {
    if searches(&stages) {
        return Ok(stages);
    }
    let brings = |at: usize| {
        let Some(("$unionWith", union)) = stage(&stages[at]) else {
            return false;
        };
        let given = union
            .as_document()
            .and_then(|u| u.get_array("pipeline").ok())
            .is_some_and(|sub| handed_on(sub).any(|field| field == GIVEN));
        let later = &stages[at + 1..];
        given || later.iter().any(|s| mentions(s, "vectorSearchScore"))
    };
    let mut held = stages.clone();
    let holds = hold(&mut held, false);
    if holds || (0..stages.len()).any(brings) {
        return carry(&held, ns, false, holds);
    }
    Ok(stages)
}

/// The stage that takes the metadata out of the documents [`hold`] put it in.
pub(crate) const RELEASE: &str = "$_secantusRelease";

/// Whether `stages` end by taking the metadata out of documents that hold it.
pub(crate) fn releases(stages: &[Bson]) -> bool {
    stages
        .iter()
        .filter_map(stage)
        .any(|(name, _)| name == RELEASE)
}

/// Whether `written` makes a field of each document the document itself.
pub(crate) fn unwraps(written: &Bson) -> bool {
    let inner = match stage(written) {
        Some(("$_secantusCarry", Bson::Document(carried))) => carried.get("stage"),
        _ => Some(written),
    };
    let path =
        |root: &Bson| matches!(root, Bson::String(p) if p.starts_with('$') && !p.starts_with("$$"));
    match inner.and_then(stage) {
        Some(("$replaceRoot", Bson::Document(spec))) => spec.get("newRoot").is_some_and(path),
        Some(("$replaceWith", root)) => path(root),
        _ => false,
    }
}

/// A document put whole into a field of another takes its metadata with it,
/// and one made the root again has it again (measured 8.2.11, 2026-12-29:
/// `[{$vectorSearch}, {$group: {_id: "$of", best: {$first: "$$ROOT"}}},
/// {$replaceRoot: {newRoot: "$best"}}]`, and so a `$rankFusion`, still reads
/// `vectorSearchScore`). Has `stages` do so where a later stage reads that
/// metadata, and take the hidden fields out again at the end. `found`: a
/// search found the documents they are run over. Whether they do.
fn hold(stages: &mut Vec<Bson>, found: bool) -> bool {
    // The stages a whole document may be put into a field by, and how; in any
    // other place the metadata would show.
    fn puts(written: &Bson) -> Option<bool> {
        fn whole(v: &Bson) -> bool {
            matches!(v, Bson::String(s) if s == "$$ROOT" || s == "$$CURRENT")
        }
        fn uses(v: &Bson) -> bool {
            match v {
                Bson::Document(d) => d.values().any(uses),
                Bson::Array(items) => items.iter().any(uses),
                v => whole(v),
            }
        }
        let Some((name, spec)) = stage(written) else {
            return Some(false);
        };
        let fields = match (name, spec) {
            ("$_secantusCarry", Bson::Document(carried)) => {
                return carried.get("stage").map_or(Some(false), puts)
            }
            ("$unionWith", _) => return Some(false),
            // What its pipelines end with, whole; `marked` looks into them.
            ("$facet", _) => return Some(true),
            ("$replaceRoot", Bson::Document(spec)) => spec.get("newRoot"),
            (_, spec) => Some(spec),
        };
        let Some(Bson::Document(fields)) = fields else {
            return if uses(spec) { None } else { Some(false) };
        };
        let mut put = false;
        for (field, value) in fields {
            let into = match (name, value) {
                ("$group", _) if field == "_id" => false,
                ("$group", Bson::Document(d)) => {
                    d.iter().next().is_some_and(|(how, arg)| match arg {
                        Bson::Document(arg)
                            if how.starts_with("$top") || how.starts_with("$bottom") =>
                        {
                            arg.get("output").is_some_and(whole)
                                && !arg.get("sortBy").is_some_and(uses)
                        }
                        arg => matches!(how.as_str(), "$first" | "$last" | "$push") && whole(arg),
                    })
                }
                ("$addFields" | "$set" | "$project" | "$replaceRoot", value) => whole(value),
                _ => false,
            };
            if !into && uses(value) {
                return None;
            }
            put |= into;
        }
        Some(put)
    }
    let reads = |s: &Bson| {
        ["vectorSearchScore", "sortKey"]
            .iter()
            .any(|kind| mentions(s, kind))
            || crate::agg_meta::reads_sort_key(s)
            || crate::agg_meta::is_loose_hand_on(s)
    };
    let ends = |s: &Bson| stage(s).is_some_and(|(name, _)| ENDS.contains(&name));
    // Behind the last one that makes a field the root, and is read behind.
    let Some(end) = (1..stages.len()).rev().find(|at| {
        unwraps(&stages[*at])
            && stages[..*at].iter().any(ends)
            && stages[*at + 1..].iter().any(reads)
    }) else {
        return false;
    };
    // `stages` with their documents marked wherever they are put into a field:
    // a stage in between may have made new ones. `None`: one is used in a way
    // that would show the metadata.
    fn marked(stages: &[Bson]) -> Option<Vec<Bson>> {
        let mark = || Bson::Document(doc! { "$set": { HELD: true } });
        let mut out = Vec::with_capacity(stages.len() + 1);
        for s in stages {
            if puts(s)? {
                out.push(mark());
            }
            let mut s = s.clone();
            if let Some((name, spec)) = s.as_document_mut().and_then(|d| d.iter_mut().next()) {
                match (name.as_str(), spec) {
                    ("$unionWith", Bson::Document(union)) => {
                        if let Ok(sub) = union.get_array_mut("pipeline") {
                            *sub = marked(sub)?;
                        }
                    }
                    ("$facet", Bson::Document(facets)) => {
                        for (_, facet) in facets.iter_mut() {
                            if let Bson::Array(sub) = facet {
                                *sub = marked(sub)?;
                                sub.push(mark());
                            }
                        }
                    }
                    _ => {}
                }
            }
            out.push(s);
        }
        Some(out)
    }
    // A search's documents always have some; others a key where a stage in
    // front of the first that ends it asks for one.
    fn has_any(stages: &[Bson]) -> bool {
        let first_end = stages
            .iter()
            .position(|s| stage(s).is_some_and(|(name, _)| ENDS.contains(&name)))
            .unwrap_or(stages.len());
        leads(stages)
            || stages[..first_end].iter().any(|s| {
                crate::agg_meta::reads_sort_key(s)
                    || crate::aggregate::sub_pipelines(s)
                        .iter()
                        .any(|(name, sub, _)| *name == "$unionWith" && has_any(sub))
            })
    }
    if !found && !has_any(&stages[..end]) {
        return false;
    }
    let Some(mut out) = marked(&stages[..end]) else {
        return false;
    };
    out.extend_from_slice(&stages[end..]);
    let writes = matches!(out.last().and_then(stage), Some(("$out" | "$merge", _)));
    let at = out.len() - usize::from(writes);
    out.insert(at, Bson::Document(doc! { RELEASE: {} }));
    *stages = out;
    true
}

/// `stages`, which take documents that hold their score under [`SCORE`],
/// with each read of the score a read of the field, and the field off again
/// at the end. `ns`: the collection the command reads. `found`: a search
/// found the documents; without it, only a `$unionWith` brings some of one.
/// `held`: a document may bring its metadata back ([`hold`]).
fn carry(stages: &[Bson], ns: &str, found: bool, held: bool) -> Result<Vec<Bson>, CommandError> {
    carry_from(stages, ns, found, found.then_some(SCORE), held)
}

/// [`carry`], with `given` the field the documents have their
/// `{$meta: "score"}` in.
fn carry_from<'a>(
    stages: &'a [Bson],
    ns: &str,
    found: bool,
    mut given: Option<&'a str>,
    held: bool,
) -> Result<Vec<Bson>, CommandError> {
    let mut out: Vec<Bson> = Vec::with_capacity(stages.len() + 1);
    // `given`: the field `{$meta: "score"}` is read from, until a `$score`
    // sets another. `lacking`: mongod runs the stage over a `$unionWith`'s
    // documents alone, which have no score.
    let (mut live, mut lacking) = (found, None::<Lacking>);
    for (at, written) in stages.iter().enumerate() {
        let Some((name, spec)) = stage(written) else {
            out.push(written.clone());
            continue;
        };
        let name = name.to_string();
        let mut spec = spec.clone();
        let mut fields: Vec<&str> = Vec::new();
        if live {
            fields.push(SCORE);
            fields.extend(given.filter(|g| *g != SCORE));
        }
        let replace = |v: &mut Bson| {
            crate::agg_meta::replace(v, "vectorSearchScore", SCORE);
            // Metadata mongod sees may come of a search, and finds unset.
            if found {
                for kind in ["geoNearDistance", "geoNearPoint"] {
                    crate::agg_meta::replace_with(v, kind, &Bson::from("$$REMOVE"));
                }
            }
            match given {
                Some(given) => {
                    crate::agg_meta::replace(v, "score", given);
                }
                None if found && !live => {
                    crate::agg_meta::replace_with(v, "score", &Bson::from("$$REMOVE"));
                }
                None => {}
            }
        };
        lacking = lacking.filter(|_| SWAPS_WITH_UNION.contains(&name.as_str()));
        if let Some(lacks) = lacking.filter(|_| name != "$unionWith") {
            let problem = [
                (lacks.score && given.is_some(), "score", "score"),
                (lacks.near && found, "geoNearDistance", "$geoNear distance"),
                (lacks.near && found, "geoNearPoint", "$geoNear point"),
            ]
            .into_iter()
            .find(|(lacks, kind, _)| *lacks && mentions(&spec, kind));
            if let Some((_, _, wanted)) = problem {
                return Err(err(
                    40218,
                    format!(
                        "Executor error during aggregate command on namespace: {ns} :: caused by \
                         :: query requires {wanted} metadata, but it is not available"
                    ),
                ));
            }
        }
        let sort = |by: &mut Document| {
            crate::agg_meta::sort_by_field(by, "vectorSearchScore", SCORE, -1);
            if let Some(given) = given {
                crate::agg_meta::sort_by_field(by, "score", given, -1);
            }
        };
        match (name.as_str(), &mut spec) {
            // A filter reads the metadata its own query supplies (measured
            // 8.2.11): none.
            ("$match", Bson::Document(filter)) => {
                if let Some((code, message)) = crate::agg_meta::filter_problem(filter) {
                    return Err(err(code, message));
                }
            }
            ("$sort", Bson::Document(by)) => sort(by),
            (
                "$setWindowFields" | "$_internalSetWindowFields" | "$fill",
                Bson::Document(window),
            ) => {
                for (part, value) in window.iter_mut() {
                    match value {
                        Bson::Document(by) if part == "sortBy" => sort(by),
                        value => replace(value),
                    }
                }
            }
            ("$facet", Bson::Document(facets)) => {
                for (_, facet) in facets.iter_mut() {
                    if let Bson::Array(stages) = facet {
                        *stages = carry_from(stages, ns, live, given, held)?;
                    }
                }
            }
            ("$lookup", Bson::Document(join)) => {
                if let Some(bound) = join.get_mut("let") {
                    replace(bound);
                }
            }
            ("$unionWith", spec) => {
                let later = |kind| stages[at + 1..].iter().any(|s| mentions(s, kind));
                let (by_search, by_score) = (later("vectorSearchScore"), later("score"));
                let near = later("geoNearDistance") || later("geoNearPoint");
                if let Some(sub) = union_pipeline(spec) {
                    if by_score || near {
                        let was = lacking.unwrap_or_default();
                        lacking = Some(Lacking {
                            score: was.score || has_score(sub).is_none(),
                            near: was.near || !leads(sub),
                        });
                    }
                    if by_search && !crate::hybrid::is_input(sub) {
                        let score = doc! { SCORE: { "$meta": "vectorSearchScore" } };
                        sub.push(Bson::Document(doc! { "$set": score }));
                    }
                    if given.is_none() && handed_on(sub).any(|field| field == GIVEN) {
                        given = Some(GIVEN);
                    }
                }
                if by_score && given == Some(SCORE) {
                    let score = doc! { GIVEN: format!("${SCORE}") };
                    out.push(Bson::Document(doc! { "$set": score }));
                    given = Some(GIVEN);
                }
                live = true;
            }
            (_, spec) => replace(spec),
        }
        if let ("$project", Bson::Document(kept)) = (name.as_str(), &mut spec) {
            if crate::agg_meta::is_inclusion(kept) {
                kept.extend(fields.iter().map(|f| ((*f).to_string(), Bson::Int32(1))));
            }
        }
        out.push(match (name.as_str(), &mut spec) {
            // One that carries the score a `$score` set.
            ("$_secantusCarry", Bson::Document(carried)) if live => {
                carried.insert("fields", fields);
                Bson::Document(doc! { "$_secantusCarry": spec })
            }
            (name, _) if live && REPLACES.contains(&name) => {
                let made = doc! { name: spec };
                Bson::Document(doc! { "$_secantusCarry": { "stage": made, "fields": fields } })
            }
            _ => Bson::Document(doc! { name.as_str(): spec }),
        });
        if ENDS.contains(&name.as_str()) {
            (live, given) = (false, None);
        } else if held && !live && unwraps(written) {
            live = true;
        }
        given = given.filter(|_| !crate::hybrid::sets_score(&name));
    }
    if live && !(held && !releases(stages)) {
        // Off before a closing `$out` / `$merge`, which would store it; not
        // where a `$unionWith` is handed them.
        let at = match out.last().and_then(stage) {
            Some(("$out" | "$merge", _)) => out.len() - 1,
            _ => out.len(),
        };
        let off: Vec<&str> = [SCORE, GIVEN]
            .into_iter()
            .filter(|f| !hands_on(&out, f))
            .collect();
        if !off.is_empty() {
            out.insert(at, Bson::Document(doc! { "$unset": off }));
        }
    }
    Ok(out)
}

/// The hidden fields `stages` end by setting for a `$unionWith` to hand on.
pub(crate) fn handed_on(stages: &[Bson]) -> impl Iterator<Item = &str> {
    let hidden = |field: &&String| field.starts_with("__secantus_meta_");
    let ends = stages.iter().rev().filter_map(stage);
    ends.map_while(move |(name, spec)| match (name, spec) {
        ("$set", Bson::Document(set)) if set.keys().all(|f| hidden(&f)) => Some(Some(set)),
        // What takes the other hidden fields off behind them.
        ("$unset", Bson::Array(_)) | (RELEASE, _) => Some(None),
        _ => None,
    })
    .flatten()
    .flat_map(Document::keys)
    .map(String::as_str)
}

/// Whether `stages` set the hidden `field` for a `$unionWith` to hand on: at
/// their end, or ahead of the stages behind the `$unionWith` that were moved
/// into them (`explain::hoist`), which pass it on.
fn hands_on(stages: &[Bson], field: &str) -> bool {
    let moved = |name: &str| name != "$unionWith" && SWAPS_WITH_UNION.contains(&name);
    (0..=stages.len())
        .rev()
        .take_while(|end| {
            let behind = stages.get(*end).and_then(stage);
            behind.is_none_or(|(name, _)| moved(name) || name == RELEASE)
        })
        .any(|end| handed_on(&stages[..end]).any(|handed| handed == field))
}

/// The stages behind a search, over the documents it found: each has its
/// score as the sort key, which a `$sort` behind it leaves (measured 8.2.11,
/// 2026-12-29).
fn behind(rest: &[Bson], ns: &str) -> Result<Vec<Bson>, CommandError> {
    let mut rest = rest.to_vec();
    let held = hold(&mut rest, true);
    let mut stages = carry(&rest, ns, true, held)?;
    let holds = |s: &Bson| *s == Bson::Document(doc! { "$set": { HELD: true } });
    if crate::agg_meta::needs_sort_metadata(&stages) {
        stages.insert(0, search_key());
    } else if stages.iter().any(holds) {
        // No stage reads it, so none takes it off a document made the root
        // again: that is done here.
        stages.insert(0, search_key());
        let writes = matches!(stages.last().and_then(stage), Some(("$out" | "$merge", _)));
        let at = stages.len() - usize::from(writes);
        let off = vec![crate::agg_meta::SORT_KEY];
        stages.insert(at, Bson::Document(doc! { "$unset": off }));
    }
    Ok(stages)
}

fn search_key() -> Bson {
    Bson::Document(doc! { "$_secantusSortKey": {
        "into": crate::agg_meta::SORT_KEY,
        "by": { SCORE: -1 },
    } })
}

/// Whether `stage` is the one that gives what a search found its sort key.
pub(crate) fn is_search_key(stage: &Bson) -> bool {
    *stage == search_key()
}

/// The read of `pipeline`, when it begins with a `$vectorSearch` or a
/// `$listSearchIndexes`, on `coll`, the name the command or stage gives.
/// `ns`: the collection the command names.
pub(crate) fn read(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    ns: &str,
    pipeline: &[Bson],
) -> Result<TextRead, CommandError> {
    let Some((name, spec)) = pipeline.first().and_then(stage) else {
        return Err(err(1, "a search is read by its first stage"));
    };
    let rest = pipeline[1..].to_vec();
    let found = |docs, rest| TextRead {
        docs,
        rest,
        filter: Document::new(),
        sort: None,
    };
    if name == LIST_STAGE {
        let spec = crate::search_index::ListSpec::parse(spec)?;
        return Ok(found(spec.list(storage, db, coll)?, rest));
    }
    let (STAGE, Bson::Document(spec)) = (name, spec) else {
        return stage_problem(name, spec).map(|()| found(Vec::new(), rest));
    };
    if coll == crate::explain::DRY {
        // `explain` checks the stages behind it; what it lists of the
        // search asks the index ([`explained`]).
        return Ok(found(Vec::new(), behind(&rest, ns)?));
    }
    crate::search_index::view_problem(storage, db, coll)?;
    let rows = Search::parse(spec)
        .map_err(|e| failed(ns, e))?
        .run(storage, db, coll, ns)?;
    if rest.is_empty() {
        let docs = rows.into_iter().map(|(d, _)| d).collect();
        return Ok(found(docs, rest));
    }
    // mongod's documents carry the score whether or not a stage reads it,
    // which the memory a sort counts for them shows.
    let docs = rows.into_iter().map(|(mut d, score)| {
        d.insert(SCORE, score);
        d
    });
    Ok(found(docs.collect(), behind(&rest, ns)?))
}
