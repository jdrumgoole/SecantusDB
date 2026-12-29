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
use crate::text_pipeline::{err, hide_from_root, stage, TextRead, REPLACES};
use crate::util::command_error;
use crate::CommandError;

/// The field a document's score is handed to the pipeline under.
pub(crate) const SCORE: &str = "__secantus_meta_vectorSearchScore";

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
                Some(n) if !(n.trunc() > 0.0) => {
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
                .chunks_exact(4)
                .all(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]) == 0.0),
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
/// they begin with: it hands its documents on in that order (measured
/// 8.2.11, 2026-12-29).
pub(crate) fn without_own_sorts(mut stages: &[Bson]) -> &[Bson] {
    let own = |s: &Bson| {
        matches!(stage(s), Some(("$sort", Bson::Document(by)))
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

/// Whether a stage behind the search reads its score.
fn reads_score(v: &Bson) -> bool {
    ["vectorSearchScore", "score", "sortKey"]
        .iter()
        .any(|kind| mentions(v, kind))
}

/// The sort key a search gives a document: its score, which a `$sort` behind
/// the search leaves (measured 8.2.11, 2026-12-29).
fn sort_key() -> Bson {
    let score = format!("${SCORE}");
    Bson::Document(doc! { "$cond": [
        { "$eq": [{ "$type": &score }, "missing"] },
        "$$REMOVE",
        [&score],
    ] })
}

/// Whether a window stage's output ranks its documents.
fn ranks(window: &Bson) -> bool {
    let output = window
        .as_document()
        .and_then(|w| w.get_document("output").ok());
    output.is_some_and(|o| {
        o.values()
            .filter_map(Bson::as_document)
            .any(|f| f.contains_key("$rank") || f.contains_key("$denseRank"))
    })
}

/// `by` with each sort by one of `kinds` a sort by the score, highest first.
fn sort_by_score(by: &mut Document, given: bool) {
    crate::agg_meta::sort_by_field(by, "vectorSearchScore", SCORE, -1);
    if given {
        crate::agg_meta::sort_by_field(by, "score", SCORE, -1);
    }
}

/// `stages`, which take documents that hold their score under [`SCORE`],
/// with each read of the score a read of the field, and the field off again
/// at the end. `ns`: the collection the command reads.
fn carry(stages: &[Bson], ns: &str) -> Result<Vec<Bson>, CommandError> {
    let mut out: Vec<Bson> = Vec::with_capacity(stages.len() + 1);
    // `given`: `{$meta: "score"}` is the search's, until a `$score` sets
    // another. `united`: documents of another collection are among them,
    // without one.
    let (mut live, mut given, mut united) = (true, true, false);
    let mut sorted = false;
    for written in stages {
        let Some((name, spec)) = stage(written) else {
            out.push(written.clone());
            continue;
        };
        let name = name.to_string();
        let mut spec = spec.clone();
        let replace = |v: &mut Bson| {
            crate::agg_meta::replace(v, "vectorSearchScore", SCORE);
            if given {
                crate::agg_meta::replace(v, "score", SCORE);
            }
            if live {
                crate::agg_meta::replace_with(v, "sortKey", &sort_key());
                hide_from_root(v, SCORE);
            }
        };
        // A rank by the sort key, which is the score where no `$sort` came
        // between.
        if live && !sorted && ranks(&spec) && name == "$_internalSetWindowFields" {
            out.push(Bson::Document(doc! { "$_secantusSortKey": {
                "into": crate::agg_meta::SORT_KEY,
                "by": { SCORE: -1 },
            } }));
        }
        sorted |= name == "$sort";
        // A sub-pipeline over another collection has a score of its own.
        let own_reads = !matches!(name.as_str(), "$lookup" | "$unionWith" | "$facet");
        if own_reads && united && given && mentions(&spec, "score") {
            return Err(err(
                40218,
                format!(
                    "Executor error during aggregate command on namespace: {ns} :: caused by :: \
                     query requires score metadata, but it is not available"
                ),
            ));
        }
        match (name.as_str(), &mut spec) {
            // A filter reads the metadata its own query supplies (measured
            // 8.2.11): none.
            ("$match", Bson::Document(filter)) => {
                if let Some((code, message)) = crate::agg_meta::filter_problem(filter) {
                    return Err(err(code, message));
                }
            }
            ("$sort", Bson::Document(by)) => sort_by_score(by, given),
            ("$setWindowFields" | "$_internalSetWindowFields", Bson::Document(window)) => {
                for (part, value) in window.iter_mut() {
                    match value {
                        Bson::Document(by) if part == "sortBy" => sort_by_score(by, given),
                        value => replace(value),
                    }
                }
            }
            ("$facet", Bson::Document(facets)) => {
                for (_, facet) in facets.iter_mut() {
                    if let Bson::Array(stages) = facet {
                        *stages = carry(stages, ns)?;
                    }
                }
            }
            ("$lookup", Bson::Document(join)) => {
                if let Some(bound) = join.get_mut("let") {
                    replace(bound);
                }
            }
            ("$unionWith", _) => united = true,
            (_, spec) => replace(spec),
        }
        if let ("$project", true, Bson::Document(fields)) = (name.as_str(), live, &mut spec) {
            if crate::agg_meta::is_inclusion(fields) {
                fields.insert(SCORE, 1);
            }
        }
        out.push(match (name.as_str(), &mut spec) {
            // One that carries the score a `$score` set.
            ("$_secantusCarry", Bson::Document(carried)) if live => {
                carried.insert("fields", vec![SCORE]);
                Bson::Document(doc! { "$_secantusCarry": spec })
            }
            (name, _) if live && REPLACES.contains(&name) => {
                let made = doc! { name: spec };
                Bson::Document(doc! { "$_secantusCarry": { "stage": made, "fields": [SCORE] } })
            }
            _ => Bson::Document(doc! { name.as_str(): spec }),
        });
        if ENDS.contains(&name.as_str()) {
            (live, given) = (false, false);
        }
        given &= !crate::hybrid::sets_score(&name);
    }
    if live {
        // Off before a closing `$out` / `$merge`, which would store it.
        let at = match out.last().and_then(stage) {
            Some(("$out" | "$merge", _)) => out.len() - 1,
            _ => out.len(),
        };
        out.insert(at, Bson::Document(doc! { "$unset": SCORE }));
    }
    Ok(out)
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
        return Ok(found(Vec::new(), carry(&rest, ns)?));
    }
    crate::search_index::view_problem(storage, db, coll)?;
    let rest = without_own_sorts(&rest).to_vec();
    let rows = Search::parse(spec)
        .map_err(|e| failed(ns, e))?
        .run(storage, db, coll, ns)?;
    let scored = rest.iter().any(|s| {
        // The window that ranks an input of a fusion.
        let window =
            |(name, spec): (&str, &Bson)| name == "$_internalSetWindowFields" && ranks(spec);
        reads_score(s) || stage(s).is_some_and(window)
    });
    let docs = rows.into_iter().map(|(mut d, score)| {
        if scored {
            d.insert(SCORE, score);
        }
        d
    });
    let docs = docs.collect();
    Ok(if scored {
        found(docs, carry(&rest, ns)?)
    } else {
        found(docs, rest)
    })
}
