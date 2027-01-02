//! Commands that name their collection by its UUID, and the ones that say
//! which UUID they expect (`collectionUUID`). Measured on mongod 8.2.11,
//! 2027-01-01.

use bson::{doc, Bson, Document};

use crate::ts_store::{buckets_ns, layout_of};
use crate::{CommandContext, CommandError, Storage};

fn binary(uuid: &[u8]) -> Bson {
    Bson::Binary(bson::Binary {
        subtype: bson::spec::BinarySubtype::Uuid,
        bytes: uuid.to_vec(),
    })
}

/// The UUID of the collection `name`. A view has none and neither has a
/// time-series collection, whose measurements are a view of its buckets:
/// those have theirs under `system.buckets.<name>`.
fn uuid_of(storage: &dyn Storage, db: &str, name: &str) -> Option<Vec<u8>> {
    // Asking for the UUID of a collection that is not there would register
    // it, so that it exists is checked first.
    let of = |name: &str| {
        storage
            .collection_uuid(db, name)
            .ok()
            .filter(|u| u.len() == 16)
    };
    if let Some(series) = name.strip_prefix(crate::ts_buckets::BUCKETS_PREFIX) {
        if layout_of(storage, db, series).is_some() {
            return of(name);
        }
    }
    if !storage.collection_exists(db, name).unwrap_or(false)
        || crate::views::is_view(storage, db, name)
        || layout_of(storage, db, name).is_some()
    {
        return None;
    }
    of(name)
}

/// The collection of `db` that has the UUID.
pub(crate) fn name_of(storage: &dyn Storage, db: &str, uuid: &[u8]) -> Option<String> {
    storage
        .list_collections(db)
        .unwrap_or_default()
        .into_iter()
        .flat_map(|name| [buckets_ns(&name), name])
        .find(|name| uuid_of(storage, db, name).as_deref() == Some(uuid))
}

/// `None` when `expected` is the UUID of `db.coll`; otherwise the collection
/// of `db` that does carry it, if any (mongod's `actualCollection`).
pub(crate) fn mismatch(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    expected: &[u8],
) -> Option<Option<String>> {
    if uuid_of(storage, db, coll).as_deref() == Some(expected) {
        return None;
    }
    Some(name_of(storage, db, expected))
}

/// What a `CollectionUUIDMismatch` says beside its message.
pub(crate) fn mismatch_info(
    db: &str,
    expected: &[u8],
    coll: &str,
    actual: Option<String>,
) -> Document {
    doc! {
        "db": db,
        "collectionUUID": binary(expected),
        "expectedCollection": coll,
        "actualCollection": actual.map_or(Bson::Null, Bson::String),
    }
}

/// The refusal of `expected` as the UUID of `db.coll`.
pub(crate) fn check(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    expected: &[u8],
) -> Result<(), CommandError> {
    match mismatch(storage, db, coll, expected) {
        None => Ok(()),
        Some(actual) => Err(CommandError::new(
            361,
            "CollectionUUIDMismatch",
            "Collection UUID does not match that specified",
        )
        .with_extra(mismatch_info(db, expected, coll, actual))),
    }
}

/// The UUID a command expects its collection to have.
pub(crate) fn expected(doc: &Document) -> Option<&[u8]> {
    match doc.get("collectionUUID") {
        Some(Bson::Binary(bin)) => Some(&bin.bytes),
        _ => None,
    }
}

/// What an aggregation checks of `collectionUUID` before it looks at its
/// stages.
pub(crate) fn aggregate_problem(
    doc: &Document,
    db: &str,
    storage: &dyn Storage,
) -> Result<(), CommandError> {
    if let Some(uuid) = expected(doc) {
        let watches = doc
            .get_array("pipeline")
            .ok()
            .and_then(|stages| stages.first()?.as_document())
            .is_some_and(|stage| stage.contains_key("$changeStream"));
        if watches {
            return Err(CommandError::new(
                4928900,
                "Location4928900",
                "collectionUUID is not supported for a change stream",
            ));
        }
        let Ok(coll) = doc.get_str("aggregate") else {
            return Err(CommandError::new(
                4928901,
                "Location4928901",
                "collectionUUID is not supported for a collectionless aggregation",
            ));
        };
        check(storage, db, coll, uuid)?;
    }
    Ok(())
}

/// `sampleId` marks a read a router samples, and no client may send one.
pub(crate) fn sample_id_problem(doc: &Document) -> Result<(), CommandError> {
    if matches!(doc.get("sampleId"), None | Some(Bson::Null)) {
        return Ok(());
    }
    Err(CommandError::new(
        72,
        "InvalidOptions",
        "Cannot specify 'sampleId' since it is an internal field",
    ))
}

/// The reply to a command whose `collectionUUID` is not its collection's, or
/// that carries a `sampleId`; `None` to run it.
pub(crate) fn refusal(name: &str, doc: &Document, ctx: &CommandContext) -> Option<Document> {
    let storage = ctx.storage.as_ref()?.as_ref();
    let db = ctx.db_name.as_str();
    let reply = |checked: Result<(), CommandError>| checked.err().map(CommandError::into_reply);
    let coll = doc.get_str(name);
    match name {
        "aggregate" => reply(aggregate_problem(doc, db, storage)),
        "insert" | "update" | "delete" => write_refusal(name, doc, ctx, storage),
        "drop" => {
            let (coll, uuid) = (coll.ok()?, expected(doc)?);
            if layout_of(storage, db, coll).is_none() {
                return reply(check(storage, db, coll, uuid));
            }
            // What is dropped is the buckets, and they are what the UUID is
            // held against; but it cannot be given for them either.
            reply(
                check(storage, db, &buckets_ns(coll), uuid).and(Err(CommandError::new(
                    72,
                    "InvalidOptions",
                    "The collectionUUID parameter cannot be passed when dropping a time-series \
                     collection",
                ))),
            )
        }
        "collMod" | "createIndexes" | "dropIndexes" | "deleteIndexes" => {
            reply(check(storage, db, coll.ok()?, expected(doc)?))
        }
        "find" => {
            if let (Ok(coll), Some(uuid)) = (coll, expected(doc)) {
                if let Err(e) = check(storage, db, coll, uuid) {
                    return Some(e.into_reply());
                }
            }
            reply(sample_id_problem(doc))
        }
        "count" => reply(sample_id_problem(doc)),
        "findAndModify" | "findandmodify" => {
            reply(
                crate::findandmodify::contradiction(doc)
                    // Refused once the command runs, which checks first.
                    .inspect_err(|_| secantus_core::deadline::count_check())
                    .and_then(|()| sample_id_problem(doc)),
            )
        }
        _ => None,
    }
}

/// A write reports the mismatch as an error of each of its statements, or of
/// the first when it is ordered; into a time-series collection, which has no
/// UUID of its own, the command fails.
fn write_refusal(
    name: &str,
    doc: &Document,
    ctx: &CommandContext,
    storage: &dyn Storage,
) -> Option<Document> {
    let db = ctx.db_name.as_str();
    let statements = match name {
        "insert" => "documents",
        "update" => "updates",
        _ => "deletes",
    };
    let listed = doc.get_array(statements).map_or(&[][..], Vec::as_slice);
    if name != "insert" {
        let sampled = listed
            .iter()
            .filter_map(Bson::as_document)
            .find_map(|statement| sample_id_problem(statement).err());
        if let Some(e) = sampled {
            return Some(e.into_reply());
        }
    }
    let (coll, uuid) = (doc.get_str(name).ok()?, expected(doc)?);
    let mut refused = check(storage, db, coll, uuid).err()?;
    if layout_of(storage, db, coll).is_some() {
        if name == "insert" {
            refused.errmsg = format!(
                "time-series insert failed: {db}.{coll} :: caused by :: {}",
                refused.errmsg
            );
        }
        return Some(refused.into_reply());
    }
    let count = match &ctx.raw_insert_documents {
        Some(raw) if name == "insert" => raw.len(),
        _ => listed.len(),
    };
    let ordered = !matches!(doc.get("ordered"), Some(Bson::Boolean(false)));
    let info = refused.extra.as_deref().cloned().unwrap_or_default();
    let errors: Vec<Document> = (0..if ordered { 1 } else { count })
        .map(|i| {
            let mut error = doc! {
                "index": i as i32,
                "code": refused.code,
                "errmsg": &refused.errmsg,
            };
            error.extend(info.clone());
            error
        })
        .collect();
    let mut reply = doc! { "n": 0_i32 };
    if name == "update" {
        reply.insert("nModified", 0_i32);
    }
    reply.insert("writeErrors", errors);
    reply.insert("ok", 1.0);
    Some(reply)
}
