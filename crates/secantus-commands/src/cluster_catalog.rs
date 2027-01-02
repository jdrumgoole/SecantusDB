//! `$listClusterCatalog`: every collection and view of a database, or of
//! every database when it runs on `admin` (measured 8.2.11, 2027-01-01).
//!
//! mongod runs the stage as others: `$_internalListCollections`, whose
//! documents are `listCollections`' entries under their namespace, and the
//! stages that join a sharded cluster's `config.collections` and
//! `config.chunks` to them. On one node nothing is tracked there, so each
//! entry is `sharded: false` and has no shards. `explain` lists the stages
//! mongod runs ([`listed`]); this server makes the entries in one
//! ([`entries`]).

use crate::util::{command_error, error_code_name};
use crate::CommandError;
use bson::{doc, Bson, Document};

pub(crate) const STAGE: &str = "$listClusterCatalog";

fn refused(code: i32, message: impl Into<String>) -> CommandError {
    CommandError::new(code, error_code_name(code), message)
}

/// Refuse a `$listClusterCatalog`, or a `$shardedDataDistribution`, which
/// only a router runs. `reads`: the pipeline it stands in reads a
/// collection, looked at before the argument.
pub(crate) fn problem(stage: &Bson, reads: bool) -> Result<(), CommandError> {
    let Some((name, spec)) = stage.as_document().and_then(|d| d.iter().next()) else {
        return Ok(());
    };
    match name.as_str() {
        "$shardedDataDistribution" => Err(match spec {
            Bson::Document(d) if d.is_empty() => refused(
                6789101,
                "The $shardedDataDistribution stage can only be run on router",
            ),
            _ => refused(
                6789100,
                "The $shardedDataDistribution stage specification must be an empty object",
            ),
        }),
        STAGE if reads => Err(refused(
            9621301,
            "The $listClusterCatalog stage must run on a database, not a collection.",
        )),
        STAGE => Options::of(spec).map(drop),
        _ => Ok(()),
    }
}

/// The parts of an entry a `$listClusterCatalog` asks for.
#[derive(Clone, Copy, Default)]
struct Options {
    shards: bool,
    tracked: bool,
    balancing: bool,
}

impl Options {
    fn of(spec: &Bson) -> Result<Options, CommandError> {
        let Bson::Document(spec) = spec else {
            return Err(refused(
                9621302,
                format!(
                    "$listClusterCatalog must take an object but found: {STAGE}: {}",
                    crate::argtypes::render_stage_value(spec)
                ),
            ));
        };
        let mut options = Options::default();
        for (field, value) in spec {
            let option = match field.as_str() {
                "shards" => &mut options.shards,
                "tracked" => &mut options.tracked,
                "balancingConfiguration" => &mut options.balancing,
                _ => {
                    return Err(refused(
                        40415,
                        format!("BSON field '{STAGE}.{field}' is an unknown field."),
                    ))
                }
            };
            let Bson::Boolean(asked) = value else {
                return Err(refused(
                    14,
                    format!(
                        "Field '{field}' should be a boolean value, but found: {}",
                        secantus_core::query::bson_type_name(value)
                    ),
                ));
            };
            *option = *asked;
        }
        Ok(options)
    }
}

/// The stage's documents: the entries of `db`, or of every database when it
/// is `admin`.
pub(crate) fn entries(
    storage: &dyn crate::storage::Storage,
    db: &str,
    spec: &Bson,
    set_member: bool,
) -> Result<Vec<Document>, CommandError> {
    let options = Options::of(spec)?;
    let databases = if db == "admin" {
        storage.list_databases().map_err(command_error)?
    } else {
        vec![db.to_string()]
    };
    let mut out = Vec::new();
    for db in databases {
        let names = crate::admin::listed_collection_names(storage, &db, set_member)?;
        for mut listed in crate::admin::collection_entries(storage, &db, &names)? {
            let name = match listed.remove("name") {
                Some(Bson::String(name)) => name,
                _ => continue,
            };
            let mut entry = doc! {
                "ns": crate::names::name_value(&format!("{db}.{name}")),
                "db": &db,
            };
            entry.extend(listed);
            entry.insert("sharded", false);
            if options.tracked {
                entry.insert("tracked", false);
            }
            if options.shards {
                entry.insert("shards", Bson::Array(Vec::new()));
            }
            out.push(entry);
        }
    }
    Ok(out)
}

/// The stages mongod runs a valid `spec` as, its source aside.
pub(crate) fn listed(spec: &Bson) -> Vec<Bson> {
    let options = Options::of(spec).unwrap_or_default();
    let info = |field: &str| format!("$firstTrackedCollectionInfo.{field}");
    let none = Bson::Array(Vec::new());
    let mut stages = vec![
        doc! { "$lookup": {
            "from": { "db": "config", "coll": "collections" },
            "as": "trackedCollectionInfo",
            "localField": "ns",
            "foreignField": "_id",
        } },
        doc! { "$addFields": {
            "firstTrackedCollectionInfo": { "$first": "$trackedCollectionInfo" },
        } },
        doc! { "$addFields": {
            "sharded": { "$and": [
                { "$ne": ["$trackedCollectionInfo", none.clone()] },
                { "$ne": [info("unsplittable"), true] },
            ] },
            "tracked": { "$ne": ["$trackedCollectionInfo", none.clone()] },
        } },
        doc! { "$addFields": {
            "shardKey": { "$cond": ["$sharded", info("key"), "$$REMOVE"] },
        } },
    ];
    if options.shards {
        stages.push(doc! { "$lookup": {
            "from": { "db": "config", "coll": "chunks" },
            "as": "matchingShards",
            "localField": "info.uuid",
            "foreignField": "uuid",
            "let": {},
            "pipeline": [
                { "$group": { "_id": null, "shards": { "$addToSet": "$shard" } } },
            ],
        } });
        stages.push(doc! { "$addFields": { "shards": { "$cond": [
            "$tracked",
            { "$first": "$matchingShards.shards" },
            { "$cond": ["$primary", ["$primary"], none] },
        ] } } });
    }
    if options.balancing {
        let enabled = doc! { "$not": [{ "$ifNull": [info("noBalance"), false] }] };
        let allowed = doc! { "$ifNull": [info("permitMigrations"), true] };
        let sharded = |then: Bson| doc! { "$cond": ["$sharded", then, "$$REMOVE"] };
        let size = doc! { "$ifNull": [
            { "$divide": [info("maxChunkSizeBytes"), 1048576] },
            null,
        ] };
        stages.push(doc! { "$addFields": {
            "balancingEnabled": sharded(
                doc! { "$and": [enabled.clone(), allowed.clone()] }.into(),
            ),
            "balancingEnabledReason": sharded(
                doc! { "enableBalancing": enabled, "allowMigrations": allowed }.into(),
            ),
            "autoMergingEnabled": sharded(
                doc! { "$ne": [info("enableAutoMerge"), false] }.into(),
            ),
            "chunkSize": sharded(size.into()),
        } });
    }
    let mut dropped = Document::new();
    if !options.tracked {
        dropped.insert("tracked", false);
    } else {
        dropped.insert("trackedCollectionInfo", false);
    }
    for field in ["firstTrackedCollectionInfo", "matchingShards", "primary"] {
        dropped.insert(field, false);
    }
    dropped.insert("trackedCollectionInfo", false);
    dropped.insert("_id", true);
    stages.push(doc! { "$project": dropped });
    stages.into_iter().map(Bson::Document).collect()
}

/// The source [`listed`]'s stages read, which takes the predicates on `db`
/// of the `$match` that reaches it; what is left of `after`, the stages
/// behind it.
pub(crate) fn source(after: Vec<Document>) -> (Document, Option<Document>, Vec<Document>) {
    let mut after = after;
    let by_db = after
        .first_mut()
        .and_then(|first| first.get_document_mut("$match").ok())
        .and_then(|filter| {
            filter.remove("db").map(|db| {
                // A comparison is listed by its operator beside another
                // predicate, and as written alone.
                let db = match db {
                    Bson::Document(_) | Bson::RegularExpression(_) => db,
                    value if filter.is_empty() => value,
                    value => doc! { "$eq": value }.into(),
                };
                (doc! { "db": db }, filter.is_empty())
            })
        });
    let Some((taken, whole)) = by_db else {
        return (doc! { "$_internalListCollections": {} }, None, after);
    };
    if whole {
        after.remove(0);
    }
    (
        doc! { "$_internalListCollections": { "match": taken.clone() } },
        Some(doc! { "$match": taken }),
        after,
    )
}
