//! Search indexes: `createSearchIndexes`, `updateSearchIndex`,
//! `dropSearchIndex`, `listSearchIndexes` and the `$listSearchIndexes` stage,
//! for indexes of type `vectorSearch`.
//!
//! mongod hands these commands to `mongot`, the process that keeps the
//! indexes. What mongod checks and answers itself was measured on 8.2.11
//! with a stand-in for that process (2026-12-29). What a definition may say
//! and what a listing shows are taken from MongoDB's documentation.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use bson::{doc, Bson, Document};
use secantus_core::query::bson_type_name;

use crate::storage::{
    NewSearchIndex, SearchIndex, SearchIndexVersion, Storage, VectorField, VectorSimilarity,
};
use crate::util::{command_error, error_code_name};
use crate::{CommandContext, CommandError, HandlerResult};

/// The type of index this server builds.
const KIND: &str = "vectorSearch";

/// The name of an index that is given none.
const DEFAULT_NAME: &str = "default";

/// The documents of a collection small enough for a command to build its
/// index before it answers. A larger one is built behind it, as every one is
/// in Atlas.
const BUILT_AT_ONCE: usize = 2_000;

fn err(code: i32, message: impl Into<String>) -> CommandError {
    CommandError::new(code, error_code_name(code), message)
}

/// A refusal of what `mongot` reads.
fn unknown_error(message: impl Into<String>) -> CommandError {
    CommandError::new(8, "UnknownError", message)
}

/// What `mongot` refuses while a stage runs, as mongod hands it on.
pub(crate) fn failed(ns: &str, message: impl std::fmt::Display) -> CommandError {
    unknown_error(format!(
        "Executor error during aggregate command on namespace: {ns} :: caused by :: {message}"
    ))
}

/// A refusal of what Atlas has and this server has not.
fn not_here(what: &str) -> CommandError {
    CommandError::new(
        238,
        "NotImplemented",
        format!("{what} not supported by this server"),
    )
}

fn wrong_type(path: &str, value: &Bson, expected: &str) -> CommandError {
    err(
        14,
        format!(
            "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
            bson_type_name(value)
        ),
    )
}

/// `doc`'s string `key`; a null is an absent field.
fn text(doc: &Document, key: &str, at: &str) -> Result<Option<String>, CommandError> {
    match doc.get(key) {
        None | Some(Bson::Null) => Ok(None),
        Some(Bson::String(s)) => Ok(Some(s.clone())),
        Some(v) => Err(wrong_type(&format!("{at}.{key}"), v, "string")),
    }
}

fn definition(doc: &Document, at: &str) -> Result<Document, CommandError> {
    let path = format!("{at}.definition");
    match doc.get("definition") {
        None | Some(Bson::Null) => Err(err(
            40414,
            format!("BSON field '{path}' is missing but a required field"),
        )),
        Some(Bson::Document(d)) => Ok(d.clone()),
        Some(v) => Err(wrong_type(&path, v, "object")),
    }
}

/// The stored part of the documents, as `storedSource` names it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Stored {
    paths: Vec<String>,
    include: bool,
}

impl Stored {
    fn parse(v: &Bson, at: &str) -> Result<Stored, String> {
        let wrong = || {
            format!(
                "\"{at}storedSource\" must be a document with one of \"include\" or \"exclude\""
            )
        };
        let spec = v.as_document().ok_or_else(wrong)?;
        let (Some((key, Bson::Array(paths))), 1) = (spec.iter().next(), spec.len()) else {
            return Err(wrong());
        };
        if key != "include" && key != "exclude" {
            return Err(wrong());
        }
        let paths = paths
            .iter()
            .map(|p| match p {
                Bson::String(p) if !p.is_empty() && !p.starts_with('$') => Ok(p.clone()),
                _ => Err(format!(
                    "\"{at}storedSource.{key}\" must be a list of paths to fields"
                )),
            })
            .collect::<Result<_, _>>()?;
        Ok(Stored {
            paths,
            include: key == "include",
        })
    }

    /// `docs` with no more than what is stored of each.
    pub(crate) fn of(&self, docs: Vec<Document>) -> Result<Vec<Document>, CommandError> {
        if self.paths.is_empty() {
            let id = |mut d: Document| {
                d.remove("_id")
                    .map_or_else(Document::new, |id| doc! { "_id": id })
            };
            return Ok(match self.include {
                true => docs.into_iter().map(id).collect(),
                false => docs,
            });
        }
        let spec: Document = self
            .paths
            .iter()
            .map(|p| (p.clone(), Bson::Int32(i32::from(self.include))))
            .collect();
        docs.iter()
            .map(|d| {
                secantus_core::projection::apply_projection(d, &spec, None).map_err(|_| {
                    unknown_error("the \"storedSource\" of the index names paths that collide")
                })
            })
            .collect()
    }
}

/// The definition of a `vectorSearch` index.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Vectors {
    pub fields: Vec<VectorField>,
    /// The paths that are indexed for filters.
    pub filters: Vec<String>,
    pub stored: Option<Stored>,
}

/// What this server has not of a definition, by the name Atlas gives it.
const NOT_HERE: &[(&str, &str)] = &[
    ("nestedRoot", "a \"nestedRoot\" in a vectorSearch index is"),
    (
        "autoEmbed",
        "fields of type \"autoEmbed\" in a vectorSearch index are",
    ),
    (
        "text",
        "fields of type \"text\" in a vectorSearch index are",
    ),
];

/// Why a definition is refused.
enum Refused {
    Wrong(String),
    NotHere(&'static str),
}

impl From<String> for Refused {
    fn from(why: String) -> Refused {
        Refused::Wrong(why)
    }
}

fn not_here_named(name: &str) -> Option<Refused> {
    NOT_HERE
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, what)| Refused::NotHere(what))
}

impl Vectors {
    /// `definition` as it is kept.
    pub(crate) fn parse(definition: &Document) -> Result<Vectors, String> {
        Vectors::read(definition, "").map_err(|e| match e {
            Refused::Wrong(why) => why,
            Refused::NotHere(what) => format!("{what} not supported by this server"),
        })
    }

    /// `definition`, given at `at` in a command.
    fn given(definition: &Document, at: &str) -> Result<Vectors, CommandError> {
        Vectors::read(definition, at).map_err(|e| match e {
            Refused::Wrong(why) => unknown_error(why),
            Refused::NotHere(what) => not_here(what),
        })
    }

    fn read(definition: &Document, at: &str) -> Result<Vectors, Refused> {
        for key in definition.keys() {
            if let Some(refused) = not_here_named(key) {
                return Err(refused);
            }
            if !matches!(key.as_str(), "fields" | "storedSource") {
                return Err(format!("\"{at}{key}\" is an unrecognized field").into());
            }
        }
        let given = match definition.get("fields") {
            None | Some(Bson::Null) => return Err(format!("\"{at}fields\" is required").into()),
            Some(Bson::Array(fields)) => fields,
            Some(_) => return Err(format!("\"{at}fields\" must be an array").into()),
        };
        let mut out = Vectors {
            fields: Vec::new(),
            filters: Vec::new(),
            stored: None,
        };
        for (i, field) in given.iter().enumerate() {
            let at = format!("{at}fields[{i}]");
            let Bson::Document(field) = field else {
                return Err(format!("\"{at}\" must be a document").into());
            };
            let string = |key: &str| match field.get(key) {
                None | Some(Bson::Null) => Err(format!("\"{at}.{key}\" is required")),
                Some(Bson::String(s)) if s.is_empty() => {
                    Err(format!("\"{at}.{key}\" cannot be empty"))
                }
                Some(Bson::String(s)) => Ok(s.clone()),
                Some(_) => Err(format!("\"{at}.{key}\" must be a string")),
            };
            let kind = string("type")?;
            if let Some(refused) = not_here_named(&kind) {
                return Err(refused);
            }
            let path = string("path")?;
            if out.fields.iter().any(|f| f.path == path) || out.filters.contains(&path) {
                return Err(format!("\"{at}.path\" names \"{path}\" more than once").into());
            }
            match kind.as_str() {
                "vector" => out.fields.push(vector_field(field, path, &at)?),
                "filter" => {
                    if let Some(key) = field.keys().find(|k| *k != "type" && *k != "path") {
                        return Err(format!("\"{at}.{key}\" is an unrecognized field").into());
                    }
                    out.filters.push(path);
                }
                _ => {
                    return Err(format!("\"{at}.type\" must be one of [vector, filter]").into());
                }
            }
        }
        if out.fields.is_empty() {
            return Err(
                format!("\"{at}fields\" must have at least one field of type \"vector\"").into(),
            );
        }
        out.stored = match definition.get("storedSource") {
            None | Some(Bson::Null | Bson::Boolean(false)) => None,
            Some(v) => Some(Stored::parse(v, at)?),
        };
        Ok(out)
    }
}

/// `field`'s string `key`, which must be one of `names`.
fn one_of<'a>(
    field: &'a Document,
    key: &str,
    names: &[&str],
    at: &str,
) -> Result<Option<&'a str>, String> {
    match field.get(key) {
        None | Some(Bson::Null) => Ok(None),
        Some(Bson::String(s)) if names.contains(&s.as_str()) => Ok(Some(s)),
        Some(_) => Err(format!(
            "\"{at}.{key}\" must be one of [{}]",
            names.join(", ")
        )),
    }
}

/// `field`'s whole number `key`, which `range` must hold.
fn whole(
    field: &Document,
    key: &str,
    range: std::ops::RangeInclusive<i64>,
    at: &str,
) -> Result<Option<usize>, String> {
    let n = match field.get(key) {
        None | Some(Bson::Null) => return Ok(None),
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Double(n)) if n.fract() == 0.0 && n.abs() < 1e15 => *n as i64,
        Some(_) => return Err(format!("\"{at}.{key}\" must be an integer")),
    };
    if !range.contains(&n) {
        return Err(format!(
            "\"{at}.{key}\" must be within bounds [{}, {}]",
            range.start(),
            range.end()
        ));
    }
    Ok(Some(n as usize))
}

fn vector_field(field: &Document, path: String, at: &str) -> Result<VectorField, String> {
    const KNOWN: &[&str] = &[
        "type",
        "path",
        "numDimensions",
        "similarity",
        "quantization",
        "indexingMethod",
        "hnswOptions",
    ];
    if let Some(key) = field.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        return Err(format!("\"{at}.{key}\" is an unrecognized field"));
    }
    let dimensions = whole(field, "numDimensions", 1..=8192, at)?
        .ok_or_else(|| format!("\"{at}.numDimensions\" is required"))?;
    let similarity = match one_of(
        field,
        "similarity",
        &["euclidean", "cosine", "dotProduct"],
        at,
    )? {
        Some("euclidean") => VectorSimilarity::Euclidean,
        Some("cosine") => VectorSimilarity::Cosine,
        Some(_) => VectorSimilarity::DotProduct,
        None => return Err(format!("\"{at}.similarity\" is required")),
    };
    // The graph holds every vector as it is stored, whatever this asks for:
    // a search is no less exact for it.
    let quantization = one_of(field, "quantization", &["none", "scalar", "binary"], at)?;
    if quantization == Some("binary") && dimensions % 8 != 0 {
        return Err(format!(
            "\"{at}.numDimensions\" must be a multiple of 8 when \"quantization\" is \"binary\""
        ));
    }
    let method = one_of(field, "indexingMethod", &["hnsw", "flat"], at)?;
    let at_options = format!("{at}.hnswOptions");
    let options = match field.get("hnswOptions") {
        None | Some(Bson::Null) => None,
        Some(Bson::Document(d)) => Some(d),
        Some(_) => return Err(format!("\"{at_options}\" must be a document")),
    };
    let mut graph = None;
    if method == Some("flat") {
        if options.is_some() {
            return Err(format!(
                "\"{at_options}\" cannot be given when \"indexingMethod\" is \"flat\""
            ));
        }
    } else {
        let none = Document::new();
        let options = options.unwrap_or(&none);
        if let Some(key) = options
            .keys()
            .find(|k| *k != "maxEdges" && *k != "numEdgeCandidates")
        {
            return Err(format!("\"{at_options}.{key}\" is an unrecognized field"));
        }
        let edges = whole(options, "maxEdges", 16..=64, &at_options)?;
        let candidates = whole(options, "numEdgeCandidates", 100..=3200, &at_options)?;
        graph = Some((edges.unwrap_or(16), candidates.unwrap_or(100)));
    }
    Ok(VectorField {
        path,
        similarity,
        dimensions,
        graph,
    })
}

/// What stops a view from being searched: mongod lets one through whose
/// stages add fields to each document or leave it out (measured 8.2.11,
/// 2026-12-29).
fn view_stage_problem(pipeline: &[Bson]) -> Option<(i32, String)> {
    fn within(v: &Bson) -> Option<(i32, String)> {
        match v {
            Bson::Document(d) => d.iter().find_map(|(k, v)| match k.as_str() {
                "$rand" | "$function" => Some((10623003, format!("{k} is not allowed"))),
                "$literal" | "$const" => None,
                _ => within(v),
            }),
            Bson::Array(items) => items.iter().find_map(within),
            Bson::String(s) => ["$$NOW", "$$CLUSTER_TIME", "$$USER_ROLES"]
                .iter()
                .any(|name| s == name || s.starts_with(&format!("{name}.")))
                .then(|| {
                    (
                        10623004,
                        "Using variables like $$NOW, $$CLUSTER_TIME, or $$USER_ROLES is not \
                         allowed"
                            .into(),
                    )
                }),
            _ => None,
        }
    }
    pipeline.iter().find_map(|stage| {
        let (name, spec) = stage.as_document()?.iter().next()?;
        match (name.as_str(), spec) {
            ("$match", Bson::Document(filter)) => {
                if filter.len() != 1 || !filter.contains_key("$expr") {
                    return Some((10623001, "$match stage can only contain $expr".into()));
                }
            }
            ("$addFields" | "$set", Bson::Document(fields)) => {
                if fields.keys().any(|k| k == "_id" || k.starts_with("_id.")) {
                    return Some((10623002, "Modifying _id field is not allowed".into()));
                }
            }
            _ => return Some((10623000, format!("{name} is not allowed"))),
        }
        within(spec)
    })
}

/// Whether `coll` is a view; mongod's refusal of a search on what cannot be
/// searched.
fn searched_view(storage: &dyn Storage, db: &str, coll: &str) -> Result<bool, CommandError> {
    let options = storage
        .get_collection_options(db, coll)
        .map_err(command_error)?;
    let problem = if options.contains_key("timeseries") {
        Some((10623000, "$_internalUnpackBucket is not allowed".into()))
    } else if options.contains_key("viewOn") {
        let (_, pipeline) = crate::aggregate::resolve_view(storage, db, coll, Vec::new())?;
        view_stage_problem(&pipeline)
    } else {
        return Ok(false);
    };
    match problem {
        None => Ok(true),
        Some((code, why)) => Err(err(
            code,
            format!(
                "Cannot perform a search operation as the view definition is incompatible with \
                 Atlas Search: {why}"
            ),
        )),
    }
}

/// [`searched_view`] of a name that may be no collection's.
pub(crate) fn view_problem(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<(), CommandError> {
    if storage.collection_exists(db, coll).map_err(command_error)? {
        searched_view(storage, db, coll)?;
    }
    Ok(())
}

/// The collection a command names, which must be there.
fn target<'a>(
    storage: &dyn Storage,
    db: &str,
    doc: &'a Document,
    command: &str,
) -> Result<&'a str, CommandError> {
    let coll = doc.get_str(command).unwrap_or_default();
    if storage.collection_exists(db, coll).map_err(command_error)? {
        return Ok(coll);
    }
    Err(err(
        26,
        format!(
            "Error retrieving collection UUID and view info :: caused by :: Collection \
             '{db}.{coll}' does not exist."
        ),
    ))
}

/// The index a command names by `name` or `id`.
#[derive(Debug, Clone, Default, PartialEq)]
struct Named {
    name: Option<String>,
    id: Option<String>,
}

impl Named {
    /// `both`: what mongod says behind "Cannot set both 'name' and 'id'".
    fn parse(doc: &Document, at: &str, both: &str) -> Result<Named, CommandError> {
        // In the order they were sent.
        for key in doc.keys().filter(|k| *k == "name" || *k == "id") {
            text(doc, key, at)?;
        }
        let out = Named {
            name: text(doc, "name", at)?,
            id: text(doc, "id", at)?,
        };
        if out.name.is_some() && out.id.is_some() {
            return Err(err(72, format!("Cannot set both 'name' and 'id'{both}.")));
        }
        Ok(out)
    }

    fn required(self) -> Result<Named, CommandError> {
        if self.name.is_none() && self.id.is_none() {
            return Err(err(72, "Must set either 'name' or 'id'."));
        }
        Ok(self)
    }

    fn is(&self, index: &SearchIndex) -> bool {
        self.name.as_ref().is_none_or(|n| *n == index.name)
            && self.id.as_ref().is_none_or(|i| *i == index.id)
    }

    fn find(&self, storage: &dyn Storage, db: &str, coll: &str) -> Result<String, CommandError> {
        let all = storage.search_indexes(db, coll).map_err(command_error)?;
        all.into_iter()
            .find(|i| self.is(i))
            .map(|i| i.id)
            .ok_or_else(|| self.not_found(db, coll))
    }

    fn not_found(&self, db: &str, coll: &str) -> CommandError {
        let asked = self.name.as_ref().or(self.id.as_ref());
        CommandError::new(
            27,
            "IndexNotFound",
            format!(
                "Search index {} does not exist in {db}.{coll}",
                asked.map_or("", String::as_str)
            ),
        )
    }
}

/// Build the indexes `ids` of `db.coll` now, when the collection is small.
fn build_if_small(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    ids: &[String],
) -> Result<(), CommandError> {
    let docs = storage
        .collection_count_at_most(db, coll, BUILT_AT_ONCE + 1)
        .map_err(command_error)?;
    if docs.is_none_or(|n| n > BUILT_AT_ONCE) {
        return Ok(());
    }
    let stop = Arc::new(AtomicBool::new(false));
    for id in ids {
        storage
            .build_search_indexes(Some(id), &stop)
            .map_err(command_error)?;
    }
    Ok(())
}

/// What a command refuses as it is parsed.
pub(crate) fn parse(command: &str, doc: &Document) -> Result<(), CommandError> {
    match command {
        "createSearchIndexes" => specs(doc).map(drop),
        "updateSearchIndex" => update_args(doc).map(drop),
        _ => Named::parse(doc, command, "").map(drop),
    }
}

/// An index `createSearchIndexes` is given.
struct Spec {
    name: Option<String>,
    kind: Option<String>,
    definition: Document,
}

fn specs(doc: &Document) -> Result<Vec<Spec>, CommandError> {
    const AT: &str = "createSearchIndexes.indexes";
    let given = match doc.get("indexes") {
        None | Some(Bson::Null) => {
            return Err(err(
                40414,
                format!("BSON field '{AT}' is missing but a required field"),
            ))
        }
        Some(Bson::Array(given)) => given,
        Some(v) => return Err(wrong_type(AT, v, "array")),
    };
    let mut out = Vec::with_capacity(given.len());
    for (i, spec) in given.iter().enumerate() {
        let spec = match spec {
            Bson::Null => continue,
            Bson::Document(spec) => spec,
            v => return Err(wrong_type(&format!("{AT}.{i}"), v, "object")),
        };
        // In the order they were sent.
        for (key, value) in spec {
            match key.as_str() {
                "name" | "type" => drop(text(spec, key, AT)?),
                "definition" if *value == Bson::Null => {}
                "definition" => drop(definition(spec, AT)?),
                _ => {
                    return Err(err(
                        40415,
                        format!("BSON field '{AT}.{key}' is an unknown field."),
                    ))
                }
            }
        }
        out.push(Spec {
            name: text(spec, "name", AT)?,
            kind: text(spec, "type", AT)?,
            definition: definition(spec, AT)?,
        });
    }
    Ok(out)
}

pub(crate) fn create(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let specs = specs(doc)?;
    let db = ctx.db_name.as_str();
    let storage = ctx.storage()?;
    // An index of no type is a `search` index, which is refused as a mongod
    // with no `mongot` refuses every one: before it looks for the collection.
    if specs
        .iter()
        .any(|s| matches!(s.kind.as_deref(), None | Some("search")))
    {
        return Err(crate::aggregate::search_not_enabled(
            crate::aggregate::SEARCH_INDEX_ATLAS_MSG,
        ));
    }
    let coll = target(storage, db, doc, "createSearchIndexes")?;
    let view = searched_view(storage, db, coll)?;
    let mut new = Vec::with_capacity(specs.len());
    for (i, spec) in specs.into_iter().enumerate() {
        let at = format!("userCommand.indexes[{i}]");
        if spec.kind.as_deref() != Some(KIND) {
            return Err(unknown_error(format!(
                "\"{at}.type\" must be one of [search, vectorSearch]"
            )));
        }
        let fields = Vectors::given(&spec.definition, &format!("{at}.definition."))?.fields;
        let name = spec.name.unwrap_or_else(|| DEFAULT_NAME.into());
        if name.is_empty() {
            return Err(unknown_error(format!("\"{at}.name\" cannot be empty")));
        }
        new.push(NewSearchIndex {
            id: bson::oid::ObjectId::new().to_hex(),
            name,
            kind: KIND.into(),
            definition: spec.definition,
            fields,
        });
    }
    if view {
        return Err(not_here("search indexes on a view are"));
    }
    let options = storage
        .get_collection_options(db, coll)
        .map_err(command_error)?;
    if options.contains_key("clusteredIndex") {
        return Err(not_here("search indexes on a clustered collection are"));
    }
    if let Some(name) = storage
        .create_search_indexes(db, coll, &new)
        .map_err(command_error)?
    {
        return Err(CommandError::new(
            68,
            "IndexAlreadyExists",
            format!("Duplicate Index: a search index named {name} exists in {db}.{coll}"),
        ));
    }
    let ids: Vec<String> = new.iter().map(|n| n.id.clone()).collect();
    build_if_small(storage, db, coll, &ids)?;
    let created: Vec<Bson> = new
        .into_iter()
        .map(|n| Bson::Document(doc! { "id": n.id, "name": n.name }))
        .collect();
    Ok(doc! { "indexesCreated": created, "ok": 1.0 })
}

fn update_args(doc: &Document) -> Result<(Named, Document), CommandError> {
    const AT: &str = "updateSearchIndex";
    for key in doc.keys().filter(|k| *k == "name" || *k == "id") {
        text(doc, key, AT)?;
    }
    let definition = definition(doc, AT)?;
    Ok((Named::parse(doc, AT, "")?.required()?, definition))
}

pub(crate) fn update(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let (named, definition) = update_args(doc)?;
    let db = ctx.db_name.as_str();
    let storage = ctx.storage()?;
    let coll = target(storage, db, doc, "updateSearchIndex")?;
    searched_view(storage, db, coll)?;
    let id = named.find(storage, db, coll)?;
    let fields = Vectors::given(&definition, "userCommand.definition.")?.fields;
    if !storage
        .update_search_index(db, coll, &id, &definition, &fields)
        .map_err(command_error)?
    {
        return Err(named.not_found(db, coll));
    }
    build_if_small(storage, db, coll, &[id])?;
    Ok(doc! { "ok": 1.0 })
}

pub(crate) fn drop_one(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let named = Named::parse(doc, "dropSearchIndex", "")?;
    let db = ctx.db_name.as_str();
    let storage = ctx.storage()?;
    let coll = target(storage, db, doc, "dropSearchIndex")?;
    // mongod hands one that names no index on.
    let named = named.required()?;
    let id = named.find(storage, db, coll)?;
    if !storage
        .drop_search_index(db, coll, &id)
        .map_err(command_error)?
    {
        return Err(named.not_found(db, coll));
    }
    Ok(doc! { "ok": 1.0 })
}

pub(crate) fn list(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let named = Named::parse(doc, "listSearchIndexes", "")?;
    let db = ctx.db_name.as_str();
    let storage = ctx.storage()?;
    let coll = target(storage, db, doc, "listSearchIndexes")?;
    let found = ListSpec(named).list(storage, db, coll)?;
    Ok(doc! {
        "cursor": {
            "id": 0_i64,
            "ns": format!("{db}.{coll}"),
            "firstBatch": found,
        },
        "ok": 1.0,
    })
}

/// A `$listSearchIndexes`.
pub(crate) struct ListSpec(Named);

impl ListSpec {
    pub(crate) fn parse(spec: &Bson) -> Result<ListSpec, CommandError> {
        const AT: &str = "$listSearchIndexes";
        let Bson::Document(spec) = spec else {
            return Err(err(
                9,
                format!(
                    "The {AT} stage specification must be an object. Found: {}",
                    bson_type_name(spec)
                ),
            ));
        };
        if let Some(key) = spec.keys().find(|k| *k != "name" && *k != "id") {
            return Err(err(
                40415,
                format!("BSON field '{AT}.{key}' is an unknown field."),
            ));
        }
        Named::parse(spec, AT, &format!(" for {AT}")).map(ListSpec)
    }

    /// The indexes of `db.coll` it asks for, as Atlas shows them.
    pub(crate) fn list(
        &self,
        storage: &dyn Storage,
        db: &str,
        coll: &str,
    ) -> Result<Vec<Document>, CommandError> {
        let all = storage.search_indexes(db, coll).map_err(command_error)?;
        Ok(all.iter().filter(|i| self.0.is(i)).map(listed).collect())
    }
}

/// An index as `$listSearchIndexes` shows it.
fn listed(index: &SearchIndex) -> Document {
    let version = |v: &SearchIndexVersion| {
        // A whole number as a driver's schema of it reads one.
        let number = i32::try_from(v.number).map_or(Bson::Int64(v.number), Bson::Int32);
        doc! { "version": number, "createdAt": v.created }
    };
    let status = |built: bool| if built { "READY" } else { "BUILDING" };
    let detail = |v: &SearchIndexVersion| {
        doc! {
            "status": status(v.built),
            "queryable": v.built,
            "definitionVersion": version(v),
            "definition": v.definition.clone(),
        }
    };
    let queryable = index.serving().is_some();
    let latest = index.versions.last();
    let state = status(latest.is_some_and(|v| v.built));
    let mut out = doc! {
        "id": &index.id,
        "name": &index.name,
        "type": &index.kind,
        "status": state,
        "queryable": queryable,
    };
    if let Some(v) = latest {
        out.insert("latestDefinitionVersion", version(v));
        out.insert("latestDefinition", v.definition.clone());
    }
    let mut host = doc! {
        "hostname": crate::dbhash::host_name(),
        "status": state,
        "queryable": queryable,
    };
    for (name, v) in ["mainIndex", "stagedIndex"].iter().zip(&index.versions) {
        host.insert(*name, detail(v));
    }
    out.insert("statusDetail", vec![host]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commands_are_registered() {
        for name in [
            "createSearchIndexes",
            "updateSearchIndex",
            "dropSearchIndex",
            "listSearchIndexes",
        ] {
            assert!(crate::lookup_for_test(name).is_some(), "{name}");
        }
    }

    fn vector(more: Document) -> Document {
        let mut field =
            doc! { "type": "vector", "path": "v", "numDimensions": 8, "similarity": "cosine" };
        field.extend(more);
        doc! { "fields": [field] }
    }

    #[test]
    fn a_definition_is_read() {
        let mut given = vector(doc! { "hnswOptions": { "maxEdges": 32 } });
        given.insert("storedSource", doc! { "include": ["a.b"] });
        let read = Vectors::parse(&given).unwrap();
        assert_eq!(read.fields[0].graph, Some((32, 100)));
        let docs = vec![doc! { "_id": 1, "a": { "b": 2, "c": 3 }, "v": 1 }];
        assert_eq!(
            read.stored.unwrap().of(docs).ok().unwrap(),
            vec![doc! { "_id": 1, "a": { "b": 2 } }]
        );
        let flat = Vectors::parse(&vector(doc! { "indexingMethod": "flat" })).unwrap();
        assert_eq!(flat.fields[0].graph, None);
    }

    #[test]
    fn a_wrong_definition_is_refused_by_the_field() {
        let refused = |d: Document, name: &str| {
            let why = Vectors::parse(&d).unwrap_err();
            assert!(why.contains(name), "{d}: {why}");
        };
        refused(doc! {}, "fields");
        refused(
            doc! { "fields": [{ "type": "filter", "path": "a" }] },
            "vector",
        );
        refused(vector(doc! { "numDimensions": 0 }), "numDimensions");
        refused(vector(doc! { "numDimensions": 8193 }), "numDimensions");
        refused(vector(doc! { "similarity": "manhattan" }), "similarity");
        refused(vector(doc! { "path": "" }), "path");
        refused(vector(doc! { "nope": 1 }), "nope");
        refused(
            vector(doc! { "hnswOptions": { "maxEdges": 65 } }),
            "hnswOptions.maxEdges",
        );
        refused(
            vector(doc! { "indexingMethod": "flat", "hnswOptions": {} }),
            "flat",
        );
        refused(
            vector(doc! { "numDimensions": 9, "quantization": "binary" }),
            "multiple of 8",
        );
        refused(vector(doc! { "type": "autoEmbed" }), "autoEmbed");
        refused(doc! { "nestedRoot": "a", "fields": [] }, "nestedRoot");
    }
}
