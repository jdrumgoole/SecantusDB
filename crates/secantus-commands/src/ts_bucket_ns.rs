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
            | "validate"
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
            let listed =
                bucket_indexes(storage.as_ref(), &db, &base, &layout).and_then(|indexes| {
                    let indexes = indexes.into_iter().map(crate::admin::listed_spec).collect();
                    crate::admin::index_cursor(doc, indexes, &ns, ctx)
                });
            Some(listed.unwrap_or_else(CommandError::into_reply))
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
            redirected.remove("rawData");
            redirected.insert(name, base);
            redirected.insert("indexes", specs);
            ctx.bucket_specs = doc.get_array("indexes").ok().cloned();
            let reply = dispatch(&redirected, ctx);
            ctx.bucket_specs = None;
            Some(reply)
        }
        "dropIndexes" | "deleteIndexes" => {
            let mut redirected = doc.clone();
            redirected.remove("rawData");
            redirected.insert(name, base);
            // An index named by its key is named by its key on the buckets.
            if let Ok(key) = doc.get_document("index") {
                if let Some(key) = ts_buckets::measurement_key(key, &layout) {
                    redirected.insert("index", key);
                }
            }
            Some(dispatch(&redirected, ctx))
        }
        // The collection is validated as its buckets.
        "validate" => {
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
            redirected.remove("rawData");
            redirected.insert(name, base.clone());
            let reply = dispatch(&redirected, ctx);
            if reply.ok_number().ok() != Some(1.0) {
                return Some(reply);
            }
            Some(doc! {
                "nIndexesWas": indexes as i32,
                "ns": format!("{db}.{base}"),
                "ok": 1.0,
            })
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
/// (8.2.11): `v`, the key on the buckets, the name, the other options, a
/// partial filter over the buckets, and the spec as asked (`originalSpec`)
/// where it was kept ([`original_spec`]). A TTL index on the time field is keyed on
/// `control.min.<time>` alone, the field the TTL monitor reads.
pub(crate) fn listed_on_buckets(ix: Document, layout: &Layout) -> Document {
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
    let original = ix.get_document(crate::admin::TS_ORIGINAL_SPEC).ok();
    let given_on_buckets = original.is_some_and(Document::is_empty);
    for (k, v) in &ix {
        if let ("partialFilterExpression", Bson::Document(filter)) = (k.as_str(), v) {
            if given_on_buckets {
                out.insert(k.clone(), filter.clone());
                continue;
            }
            // `createIndexes` refuses a filter that has none.
            if let Ok(over_buckets) = crate::timeseries::index_bucket_filter(
                filter,
                &layout.time,
                layout.meta.as_deref(),
                layout.span_ms,
            ) {
                out.insert(k.clone(), over_buckets);
            }
            continue;
        }
        let skip = matches!(k.as_str(), "v" | "key" | "name")
            || crate::admin::INDEX_CATALOG_ONLY.contains(&k.as_str());
        if !skip {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(original) = original.filter(|o| !o.is_empty()) {
        out.insert("originalSpec", original.clone());
    }
    out
}

/// The spec asked for, which mongod keeps beside the one on the buckets when
/// that does not say it all: an index on a measurement's own fields or a
/// partial one (measured 8.2.11, 2027-01-01). Its fields are as sent but for
/// `ns`, then `v`; the collation the index has goes last.
pub(crate) fn original_spec(
    asked: &Document,
    collation: Option<&Bson>,
    layout: &Layout,
) -> Option<Document> {
    let of_measurements = asked.get_document("key").is_ok_and(|key| {
        key.keys().any(|field| {
            let of_meta = layout.meta.as_deref().is_some_and(|meta| {
                field
                    .strip_prefix(meta)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            });
            field != &layout.time && !of_meta
        })
    });
    if !of_measurements && !asked.contains_key("partialFilterExpression") {
        return None;
    }
    let mut original: Document = asked
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "ns" | "collation" | "originalSpec"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !original.contains_key("v") {
        original.insert("v", 2_i32);
    }
    if let Some(collation) = collation {
        original.insert("collation", collation.clone());
    }
    Some(original)
}

/// A spec of a time-series collection's index as mongod quotes it when it
/// refuses it: the fields as sent, then the key on the buckets, then the spec
/// as sent when that is kept ([`original_spec`]).
pub(crate) fn quoted_spec(asked: &Document, layout: &Layout) -> Document {
    let mut out: Document = asked
        .iter()
        .filter(|(k, _)| k.as_str() != "key")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Ok(filter) = asked.get_document("partialFilterExpression") {
        if let Ok(over_buckets) = crate::timeseries::index_bucket_filter(
            filter,
            &layout.time,
            layout.meta.as_deref(),
            layout.span_ms,
        ) {
            out.insert("partialFilterExpression", over_buckets);
        }
    }
    if let Ok(key) = asked.get_document("key") {
        out.insert("key", ts_buckets::bucket_key(key, layout));
    }
    if original_spec(asked, None, layout).is_some() {
        out.insert("originalSpec", asked.clone());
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
