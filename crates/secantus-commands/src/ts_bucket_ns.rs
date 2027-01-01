//! Commands that name `system.buckets.<name>` directly.
//!
//! The bucket namespace is a real collection (`ts_store`); most commands
//! read and write it as any other. The ones handled here are those whose
//! answer involves the time-series collection: its indexes, which are kept
//! on the collection, copied over the buckets when a plain key
//! (`ts_store::sync_bucket_indexes`), and listed here in bucket form, dropping the buckets
//! (which drops the collection), and writing a bucket by hand, which the
//! bucket catalog has to hear about. Shapes were read from `mongod` 8.2.11.

use crate::util::ReplyOk;
use bson::{doc, Bson, Document};

use crate::ts_buckets::{self, Layout};
use crate::{dispatch, CommandContext, CommandError};

/// The reply to `name` when it targets the bucket namespace of a time-series
/// collection and is one of the commands handled here.
pub(crate) fn intercept(name: &str, doc: &Document, ctx: &mut CommandContext) -> Option<Document> {
    let handled = matches!(
        name,
        "update"
            | "delete"
            | "findAndModify"
            | "findandmodify"
            | "listIndexes"
            | "createIndexes"
            | "dropIndexes"
            | "deleteIndexes"
            | "drop"
    );
    if !handled {
        return None;
    }
    let buckets = doc.get_str(name).ok()?.to_string();
    let storage = ctx.storage.clone()?;
    let db = ctx.db_name.clone();
    let (base, options) = ts_buckets::bucketed(storage.as_ref(), &db, &buckets)?;
    let layout = Layout::of(&options)?;
    let ns = format!("{db}.{buckets}");
    match name {
        // A write to a bucket by hand: the catalog forgets the buckets it
        // may change (mongod's `directWriteStart` clears them), and the
        // write runs on the buckets as on any collection.
        "update" | "delete" | "findAndModify" | "findandmodify" => {
            forget_written(storage.as_ref(), &db, &buckets, name, doc);
            None
        }
        "listIndexes" => {
            let listed: Vec<Bson> = match bucket_indexes(storage.as_ref(), &db, &base, &layout) {
                Ok(indexes) => indexes.into_iter().map(Bson::Document).collect(),
                Err(e) => return Some(e.into_reply()),
            };
            Some(doc! {
                "cursor": { "id": 0_i64, "ns": ns, "firstBatch": listed },
                "ok": 1.0,
            })
        }
        "createIndexes" => {
            let mut specs = Vec::new();
            for spec in doc.get_array("indexes").ok()?.iter() {
                let mut spec = spec.as_document()?.clone();
                let key = spec.get_document("key").ok()?;
                let Some(key) = ts_buckets::measurement_key(key, &layout) else {
                    return Some(
                        CommandError::new(
                            115,
                            "CommandNotSupported",
                            format!(
                                "an index on {ns} must be one the time-series collection can \
                                 show: this server keeps a time-series collection's indexes \
                                 on the collection"
                            ),
                        )
                        .into_reply(),
                    );
                };
                spec.insert("key", key);
                specs.push(Bson::Document(spec));
            }
            let mut redirected = doc.clone();
            redirected.insert(name, base);
            redirected.insert("indexes", specs);
            Some(dispatch(&redirected, ctx))
        }
        "dropIndexes" | "deleteIndexes" => {
            let mut redirected = doc.clone();
            redirected.insert(name, base);
            Some(dispatch(&redirected, ctx))
        }
        // The buckets are the collection: dropping them drops it.
        _ => {
            let indexes = storage
                .list_indexes(&db, &base)
                .map(|ix| {
                    ix.iter()
                        .filter(|i| i.get_str("name") != Ok("_id_"))
                        .count()
                })
                .unwrap_or(0);
            let mut redirected = doc.clone();
            redirected.insert(name, base);
            let reply = dispatch(&redirected, ctx);
            if reply.ok_number().ok() != Some(1.0) {
                return Some(reply);
            }
            Some(doc! { "nIndexesWas": indexes as i32, "ok": 1.0 })
        }
    }
}

/// The indexes of `system.buckets.<base>` as `listIndexes` lists them: the
/// time-series collection's own, each keyed as mongod keys it on the
/// buckets, and no `_id` index.
pub(crate) fn bucket_indexes(
    storage: &dyn crate::storage::Storage,
    db: &str,
    base: &str,
    layout: &Layout,
) -> Result<Vec<Document>, CommandError> {
    let indexes = storage
        .list_indexes(db, base)
        .map_err(crate::util::command_error)?;
    Ok(indexes
        .into_iter()
        .filter(|ix| ix.get_str("name") != Ok("_id_"))
        .map(|ix| listed_on_buckets(ix, layout))
        .collect())
}

/// One index of a time-series collection as mongod lists it on the buckets
/// (8.2.11): `v`, the key on the buckets, the name, the partial filter over
/// the buckets, the other options, and the spec as asked (`originalSpec`)
/// for a partial index. A TTL index on the time field is keyed on
/// `control.min.<time>` alone, the field the TTL monitor reads.
fn listed_on_buckets(ix: Document, layout: &Layout) -> Document {
    let mut out = Document::new();
    if let Some(v) = ix.get("v") {
        out.insert("v", v.clone());
    }
    if let Ok(key) = ix.get_document("key") {
        let ttl_on_time = ix.contains_key("expireAfterSeconds")
            && key.len() == 1
            && key.keys().next().map(String::as_str) == Some(layout.time.as_str());
        let bucket_key = if ttl_on_time {
            let mut k = Document::new();
            for (_, direction) in key {
                k.insert(format!("control.min.{}", layout.time), direction.clone());
            }
            k
        } else {
            ts_buckets::bucket_key(key, layout)
        };
        out.insert("key", bucket_key);
    }
    if let Some(name) = ix.get("name") {
        out.insert("name", name.clone());
    }
    if let Ok(filter) = ix.get_document("partialFilterExpression") {
        // `createIndexes` refuses a filter that has none.
        if let Ok(over_buckets) = crate::timeseries::index_bucket_filter(
            filter,
            &layout.time,
            layout.meta.as_deref(),
            layout.span_ms,
        ) {
            out.insert("partialFilterExpression", over_buckets);
        }
    }
    for (k, v) in &ix {
        let skip = matches!(k.as_str(), "v" | "key" | "name" | "partialFilterExpression")
            || crate::admin::INDEX_CATALOG_ONLY.contains(&k.as_str());
        if !skip {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Ok(original) = ix.get_document(crate::admin::TS_ORIGINAL_SPEC) {
        out.insert("originalSpec", original.clone());
    } else if out.get_document("key").is_ok_and(|key| {
        key.values()
            .any(|kind| kind.as_str() == Some("2dsphere_bucket"))
    }) {
        // Its key on the buckets does not say what was asked for.
        let asked: Document = ["name", "key", "v"]
            .iter()
            .filter_map(|k| Some((k.to_string(), ix.get(k)?.clone())))
            .collect();
        out.insert("originalSpec", asked);
    }
    out
}

/// [`forget_written`] for a write run by another command, when `coll` is the
/// buckets of a time-series collection.
pub(crate) fn note_write(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    name: &str,
    doc: &Document,
) {
    if coll.starts_with(ts_buckets::BUCKETS_PREFIX) {
        forget_written(storage, db, coll, name, doc);
    }
}

/// Forget, in the bucket catalog, every bucket a write's filters match.
fn forget_written(
    storage: &dyn crate::storage::Storage,
    db: &str,
    buckets: &str,
    name: &str,
    doc: &Document,
) {
    let Some(catalog) = storage.open_buckets() else {
        return;
    };
    let Ok(uuid) = storage.collection_uuid(db, buckets) else {
        return;
    };
    let filters: Vec<Document> = match name {
        "update" | "delete" => {
            let field = if name == "update" {
                "updates"
            } else {
                "deletes"
            };
            doc.get_array(field)
                .map(|a| {
                    a.iter()
                        .filter_map(Bson::as_document)
                        .map(|s| s.get_document("q").cloned().unwrap_or_default())
                        .collect()
                })
                .unwrap_or_default()
        }
        _ => vec![doc.get_document("query").cloned().unwrap_or_default()],
    };
    for filter in filters {
        // A filter the store cannot read fails the write too; a bucket that
        // changed all the same is found out by its own insert, which writes
        // only over what it read.
        let rows = storage
            .find(db, buckets, &filter, None, None)
            .unwrap_or_default();
        for raw in rows {
            if let Ok(d) = secantus_core::bsondoc::from_bytes(&raw[..]) {
                if let Some(Bson::ObjectId(id)) = d.get("_id") {
                    catalog.changed(&uuid, id);
                }
            }
        }
    }
}
