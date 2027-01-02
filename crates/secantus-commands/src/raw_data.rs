//! `rawData: true`: a time-series collection's buckets in place of its
//! measurements.
//!
//! mongod 8.2.11 runs such a command on `system.buckets.<name>`, whatever
//! it does to it (measured 2027-01-01). What a client still sees of the name
//! it sent: an `aggregate`'s cursor and a `distinct` are on `<name>`, the
//! line and profile entry show the command as sent, and the privileges are
//! checked on `<name>` ([`crate::authz`]). A view, a collection of any other
//! kind and one that does not exist are read as without it, and so is a
//! collection a stage of a pipeline names.

use bson::{Bson, Document};

use crate::cursors::CursorRegistry;
use crate::storage::Storage;
use crate::ts_buckets::BUCKETS_PREFIX;
use crate::CommandContext;

/// Whether a command asks for raw data.
pub(crate) fn asked(doc: &Document) -> bool {
    doc.get("rawData") == Some(&Bson::Boolean(true))
}

/// The bucket collection of `coll`, when that is a time-series collection.
fn buckets(storage: &dyn Storage, db: &str, coll: &str) -> Option<String> {
    let options = storage.get_collection_options(db, coll).ok()?;
    options
        .contains_key("timeseries")
        .then(|| format!("{BUCKETS_PREFIX}{coll}"))
}

/// A command that asks for raw data, named for the buckets it runs on;
/// `None` when it runs as sent.
pub(crate) fn routed(storage: &dyn Storage, db: &str, doc: &Document) -> Option<Document> {
    if !asked(doc) {
        return None;
    }
    let name = doc.keys().next()?;
    if name == "bulkWrite" {
        return bulk_write(storage, doc);
    }
    let coll = doc.get_str(name).ok()?;
    let mut on_buckets = doc.clone();
    on_buckets.insert(name.clone(), buckets(storage, db, coll)?);
    Some(on_buckets)
}

/// A `bulkWrite` whose time-series collections are named for their buckets.
fn bulk_write(storage: &dyn Storage, doc: &Document) -> Option<Document> {
    let mut named = doc.get_array("nsInfo").ok()?.clone();
    let mut any = false;
    for entry in named.iter_mut().filter_map(Bson::as_document_mut) {
        let Some((db, coll)) = entry.get_str("ns").ok().and_then(|ns| ns.split_once('.')) else {
            continue;
        };
        if let Some(buckets) = buckets(storage, db, coll) {
            let ns = format!("{db}.{buckets}");
            entry.insert("ns", ns);
            any = true;
        }
    }
    if !any {
        return None;
    }
    let mut on_buckets = doc.clone();
    on_buckets.insert("nsInfo", named);
    Some(on_buckets)
}

/// The command as sent, from the one that ran on the buckets of `coll`.
pub(crate) fn as_sent(mut doc: Document, coll: &str) -> Document {
    if let Some(name) = doc.keys().next().cloned() {
        doc.insert(name, coll);
    }
    doc
}

/// The reply to a command on the buckets of `coll`: an `aggregate`'s cursor
/// is on the collection it named, and every cursor knows the name sent.
pub(crate) fn answered(
    name: &str,
    coll: &str,
    reply: &mut Document,
    cursors: Option<&CursorRegistry>,
    ctx_db: &str,
) {
    let Ok(cursor) = reply.get_document_mut("cursor") else {
        return;
    };
    let named = (name == "aggregate").then(|| format!("{ctx_db}.{coll}"));
    if let (Some(ns), true) = (&named, cursor.contains_key("ns")) {
        cursor.insert("ns", ns.clone());
    }
    let id = cursor.get("id").and_then(crate::util::as_i64).unwrap_or(0);
    if let (Some(cursors), true) = (cursors, id != 0) {
        cursors.set_raw(id, coll, named);
    }
}

/// The `queryShapeHash` of a query as sent: a `rawData` one has its own as
/// an `aggregate` and none otherwise.
pub(crate) fn shape_hash(ctx: &CommandContext, request: &Document) -> Option<String> {
    let name = request.keys().next()?.as_str();
    if name == "explain" {
        return shape_hash(ctx, request.get_document("explain").ok()?);
    }
    let coll = request.get_str(name).ok();
    // Run on the buckets already, or explained and so still as sent.
    let sent = match (&ctx.raw_data, coll) {
        (Some(named), Some(_)) => Some(as_sent(request.clone(), named)),
        _ if asked(request) && coll.is_some() => ctx
            .storage
            .as_ref()
            .and_then(|s| routed(s.as_ref(), &ctx.db_name, request))
            .map(|_| request.clone()),
        _ => None,
    };
    match sent {
        Some(sent) if name == "aggregate" => crate::query_shape::hash(&ctx.db_name, &sent),
        Some(_) => None,
        None => crate::query_shape::hash(&ctx.db_name, request),
    }
}

/// The buckets collection the line and profile entry of an `explain` of a
/// raw `count` name; one of any other raw command names the collection
/// (measured 8.2.11, 2027-01-02).
pub(crate) fn explained_count(ctx: &CommandContext, request: &Document) -> Option<String> {
    let inner = request.get_document("explain").ok()?;
    if inner.keys().next().map(String::as_str) != Some("count") {
        return None;
    }
    let on_buckets = routed(ctx.storage.as_ref()?.as_ref(), &ctx.db_name, inner)?;
    on_buckets.get_str("count").ok().map(str::to_string)
}

/// The buckets collection the line and profile entry of a raw command name:
/// every command's but an `aggregate`'s, a `distinct`'s and a
/// `listIndexes`'s, which name the collection, and an `update`'s and a
/// `delete`'s, whose statements alone name one.
pub(crate) fn line_collection(ctx: &CommandContext, name: &str) -> Option<String> {
    let coll = ctx.raw_data.as_ref()?;
    matches!(
        name,
        "find" | "count" | "insert" | "findAndModify" | "findandmodify"
    )
    .then(|| format!("{BUCKETS_PREFIX}{coll}"))
}
