//! `$listCatalog`: the catalog entry of every collection and view, read
//! from the store's `_mdb_catalog` as mongod reads its own (RM-928).
//!
//! mongod 8.2.11 lists each collection's catalog row after `{db, name, type:
//! "collection"}`: `{md: {ns, options: {uuid, ...}, indexes: [{spec, ready,
//! multikey, multikeyPaths}]}, idxIdent, ident, ns}`. The rows come in
//! RecordId order, which is creation order: a renamed collection keeps its
//! place. An ident is a WiredTiger table's name without its `table:`. Then
//! comes each view (and each time-series collection, as the view mongod
//! keeps over its buckets) as `{db, name, type, _id, viewOn, pipeline, ns}`.
//! That the idents name this store's own tables was decided 2026-10-15.

use crate::util::command_error;
use crate::CommandError;
use bson::{doc, Bson, Document};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};

pub(crate) const STAGE: &str = "$listCatalog";

thread_local! {
    /// Whether the server running this thread's pipeline is a replica-set
    /// member, which has a `local.oplog.rs`.
    static SET_MEMBER: Cell<bool> = const { Cell::new(false) };
}

/// Say whether the server running this thread's pipeline is a set member.
pub(crate) fn set_member(member: bool) {
    SET_MEMBER.with(|m| m.set(member));
}

/// What mongod refuses first about a `$listCatalog` in `pipeline`
/// (8.2.11), before it looks at where the stage stands: a specification
/// that is not `{}` (6200600).
pub(crate) fn spec_problem(pipeline: &[Bson]) -> Result<(), CommandError> {
    for stage in pipeline {
        let Some(spec) = stage.as_document().and_then(|d| d.get(STAGE)) else {
            continue;
        };
        if !matches!(spec, Bson::Document(d) if d.is_empty()) {
            return Err(CommandError::new(
                6200600,
                "Location6200600",
                "The $listCatalog stage specification must be an empty object",
            ));
        }
    }
    Ok(())
}

/// Where mongod lets a `$listCatalog` stand (8.2.11): first (40602), and
/// collectionless only on `admin` (73).
pub(crate) fn place_problem(
    pipeline: &[Bson],
    db: &str,
    coll: Option<&str>,
) -> Result<(), CommandError> {
    let named = |stage: &Bson| stage.as_document().is_some_and(|d| d.contains_key(STAGE));
    if pipeline.iter().skip(1).any(named) {
        return Err(not_first());
    }
    match pipeline.first().filter(|stage| named(stage)) {
        None => Ok(()),
        Some(_) if coll.is_none() && db != "admin" => Err(CommandError::new(
            73,
            "InvalidNamespace",
            "Collectionless $listCatalog must be run against the 'admin' database with \
             {aggregate: 1}",
        )),
        Some(_) => Ok(()),
    }
}

/// mongod's refusal of a `$listCatalog` that is not the first stage, which
/// is also what reading one through a view gets: the view's own stages go
/// in front of it.
pub(crate) fn not_first() -> CommandError {
    CommandError::new(
        40602,
        "Location40602",
        "$listCatalog is only valid as the first stage in a pipeline",
    )
}

/// The stage's documents: every collection's and view's entry when `coll`
/// is `None` (run on `admin`), else the entry of collection `db.coll`, none
/// when there is no such collection.
pub(crate) fn entries(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: Option<&str>,
) -> Result<Vec<Document>, CommandError> {
    let set_member = SET_MEMBER.with(Cell::get);
    let databases = match coll {
        Some(_) => vec![db.to_string()],
        None => storage.list_databases().map_err(command_error)?,
    };
    // The collections to list: a standalone's oplog table has a row, but
    // is no collection of its `local`.
    let mut wanted = HashSet::new();
    let mut views: HashMap<String, Vec<Document>> = HashMap::new();
    for db in &databases {
        let names = crate::admin::listed_collection_names(storage, db, set_member)?;
        let listed = crate::admin::collection_entries(storage, db, &names)?;
        for entry in &listed {
            let name = entry.get_str("name").unwrap_or_default();
            if coll.is_some_and(|c| c != name) {
                continue;
            }
            match entry.get_str("type") {
                Ok("collection") => {
                    wanted.insert(format!("{db}.{name}"));
                }
                _ if coll.is_some() => return Err(not_first()),
                _ => {}
            }
        }
        if coll.is_none() {
            views.insert(db.clone(), view_entries(storage, db, &listed)?);
        }
    }
    let mut collections: Vec<Document> = storage
        .catalog_entries()
        .map_err(command_error)?
        .into_iter()
        .filter(|row| row.get_str("ns").is_ok_and(|ns| wanted.contains(ns)))
        .filter_map(collection_entry)
        .collect();
    for entry in &mut collections {
        list_asked_versions(storage, entry)?;
    }
    // mongod reads each database's `system.views` where its scan of the
    // catalog met it.
    let mut listed_views = Vec::new();
    for entry in &collections {
        if entry.get_str("name") == Ok("system.views") {
            let db = entry.get_str("db").unwrap_or_default();
            listed_views.extend(views.remove(db).unwrap_or_default());
        }
    }
    Ok(collections.into_iter().chain(listed_views).collect())
}

/// One collection's entry, from its catalog row.
fn collection_entry(row: Document) -> Option<Document> {
    let (db, name) = row.get_str("ns").ok()?.split_once('.')?;
    let mut entry = doc! { "db": db, "name": name, "type": "collection" };
    if db == "config" {
        entry.insert("configDebugDump", false);
    }
    entry.extend(row);
    Some(entry)
}

/// List each index of `entry` as the version it was asked for. Its row says
/// 2 whatever that was, as its table is keyed as a version 2 index's is
/// (RM-1063); mongod keys a version 1 index as one, and its row says so.
fn list_asked_versions(
    storage: &dyn crate::storage::Storage,
    entry: &mut Document,
) -> Result<(), CommandError> {
    let (Ok(db), Ok(name)) = (entry.get_str("db"), entry.get_str("name")) else {
        return Ok(());
    };
    let asked: HashMap<String, Bson> = storage
        .list_indexes(db, name)
        .map_err(command_error)?
        .into_iter()
        .filter_map(|ix| Some((ix.get_str("name").ok()?.to_string(), ix.get("v")?.clone())))
        .collect();
    let Some(Bson::Array(indexes)) = entry
        .get_document_mut("md")
        .ok()
        .and_then(|md| md.get_mut("indexes"))
    else {
        return Ok(());
    };
    for index in indexes {
        let Some(Ok(spec)) = index
            .as_document_mut()
            .map(|ix| ix.get_document_mut("spec"))
        else {
            continue;
        };
        if let Some(v) = spec.get_str("name").ok().and_then(|n| asked.get(n)) {
            spec.insert("v", v.clone());
        }
    }
    Ok(())
}

/// The entries of `db`'s views and time-series collections, from the
/// definitions mongod keeps in `system.views`, in that collection's order
/// (the views' creation order).
fn view_entries(
    storage: &dyn crate::storage::Storage,
    db: &str,
    listed: &[Document],
) -> Result<Vec<Document>, CommandError> {
    let mut order = HashMap::new();
    for blob in storage
        .find(db, "system.views", &Document::new(), None, None)
        .map_err(command_error)?
    {
        let view = secantus_core::bsondoc::from_bytes(&blob)
            .map_err(|e| CommandError::new(22, "InvalidBSON", e.to_string()))?;
        if let Ok(id) = view.get_str("_id") {
            order.insert(id.to_string(), order.len());
        }
    }
    let mut definitions = crate::ts_buckets::view_definitions(storage, db)?;
    definitions.sort_by_key(|d| {
        let at = d.get_str("_id").ok().and_then(|id| order.get(id));
        at.copied().unwrap_or(usize::MAX)
    });
    let mut out = Vec::new();
    for definition in definitions {
        let id = definition.get_str("_id").unwrap_or_default().to_string();
        let name = id
            .strip_prefix(&format!("{db}."))
            .unwrap_or(&id)
            .to_string();
        let kind = listed
            .iter()
            .find(|e| e.get_str("name") == Ok(name.as_str()))
            .and_then(|e| e.get_str("type").ok())
            .unwrap_or("view")
            .to_string();
        let mut entry = doc! { "db": db, "name": &name, "type": kind };
        entry.extend(definition);
        entry.insert("ns", id);
        out.push(entry);
    }
    Ok(out)
}
