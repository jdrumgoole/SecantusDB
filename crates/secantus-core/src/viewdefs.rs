//! How mongod 8.2.11 records a view and a time-series collection on disk.
//!
//! A view is no collection there: it is one document of its database's
//! `system.views` collection, `{_id: "<db>.<name>", viewOn, pipeline,
//! collation?}`, and nothing else (no table, no `_mdb_catalog` row). A
//! time-series collection is the same kind of document, a view over its
//! `system.buckets.<name>` collection that unpacks the buckets, and the
//! buckets collection's catalog options carry the bucket validator and the
//! `timeseries` options. Measured on mongod 8.2.11 (storage-model plan,
//! phase 7): `system.views` after creating views with and without a
//! collation, a view on a view, and time-series collections with and
//! without a `metaField` and an `expireAfterSeconds`.

use bson::{doc, Bson, Document};

/// The name of a database's view catalog collection.
pub const SYSTEM_VIEWS: &str = "system.views";

/// The prefix of a time-series collection's buckets collection.
pub const BUCKETS_PREFIX: &str = "system.buckets.";

/// The stage mongod's view of a time-series collection with the options
/// `ts` unpacks its buckets with: `timeField`, `metaField` when there is
/// one, and `bucketMaxSpanSeconds`, in that order.
pub fn unpack_stage(ts: &Document) -> Document {
    let mut unpack = Document::new();
    for field in ["timeField", "metaField", "bucketMaxSpanSeconds"] {
        if let Some(v) = ts.get(field) {
            unpack.insert(field, v.clone());
        }
    }
    doc! { "$_internalUnpackBucket": unpack }
}

/// The `system.views` document of `db.name` when its stored options make it
/// a view (`viewOn`, `viewPipeline`, `collation`) or a time-series
/// collection (`timeseries`); `None` for any other collection.
pub fn view_definition(db: &str, name: &str, options: &Document) -> Option<Document> {
    let mut entry = doc! { "_id": format!("{db}.{name}") };
    if let Ok(view_on) = options.get_str("viewOn") {
        entry.insert("viewOn", view_on);
        entry.insert(
            "pipeline",
            options
                .get_array("viewPipeline")
                .cloned()
                .unwrap_or_default(),
        );
        if let Ok(collation) = options.get_document("collation") {
            entry.insert("collation", collation.clone());
        }
    } else if let Ok(ts) = options.get_document("timeseries") {
        entry.insert("viewOn", format!("{BUCKETS_PREFIX}{name}"));
        entry.insert("pipeline", vec![Bson::Document(unpack_stage(ts))]);
    } else {
        return None;
    }
    Some(entry)
}

/// The validator mongod gives `system.buckets.<name>` for a collection whose
/// time field is `time`.
pub fn buckets_validator(time: &str) -> Document {
    let bound = doc! {
        "bsonType": "object",
        "required": [time],
        "properties": { time: { "bsonType": "date" } },
    };
    doc! { "$jsonSchema": {
        "bsonType": "object",
        "required": ["_id", "control", "data"],
        "properties": {
            "_id": { "bsonType": "objectId" },
            "control": {
                "bsonType": "object",
                "required": ["version", "min", "max"],
                "properties": {
                    "version": { "bsonType": "number" },
                    "min": bound.clone(),
                    "max": bound,
                    "closed": { "bsonType": "bool" },
                    "count": { "bsonType": "number", "minimum": 1 },
                },
                "additionalProperties": false,
            },
            "data": { "bsonType": "object" },
            "meta": {},
        },
        "additionalProperties": false,
    } }
}

/// The catalog options mongod 8.2.11 keeps for `system.buckets.<name>`, from
/// the buckets collection's own stored options (`own`, its `uuid` among
/// them) and the time-series collection's (`ts_options`): `uuid`,
/// `validator`, `clusteredIndex: true`, `expireAfterSeconds` when the
/// collection has one, `timeseries`, then whatever else `own` holds.
pub fn buckets_catalog_options(own: &Document, ts_options: &Document) -> Option<Document> {
    let ts = ts_options.get_document("timeseries").ok()?;
    let time = ts.get_str("timeField").ok()?;
    let mut out = Document::new();
    if let Some(uuid) = own.get("uuid") {
        out.insert("uuid", uuid.clone());
    }
    out.insert("validator", buckets_validator(time));
    out.insert("clusteredIndex", true);
    // Null is how `collMod` with `expireAfterSeconds: "off"` is kept here;
    // mongod keeps no field (RM-740).
    if let Some(expire) = ts_options
        .get("expireAfterSeconds")
        .filter(|v| !matches!(v, Bson::Null))
    {
        out.insert("expireAfterSeconds", expire.clone());
    }
    out.insert("timeseries", ts.clone());
    for (k, v) in own {
        if !out.contains_key(k) && k != "clusteredIndex" {
            out.insert(k.clone(), v.clone());
        }
    }
    Some(out)
}

/// Collection options as mongod 8.2.11 keeps them in its catalog and lists
/// them: its order (`uuid` first), whatever order they were given or set
/// in, and none that is at its default. `own` is the options as the
/// registry keeps them, where an option switched off may be kept as null,
/// `{}` or `{enabled: false}`. An option not named here keeps its place
/// after those that are.
pub fn listed_options(own: &Document) -> Document {
    const ORDER: [&str; 17] = [
        "uuid",
        "capped",
        "size",
        "max",
        "autoIndexId",
        "changeStreamPreAndPostImages",
        "storageEngine",
        "indexOptionDefaults",
        "validator",
        "validationLevel",
        "validationAction",
        "viewOn",
        "pipeline",
        "collation",
        "clusteredIndex",
        "expireAfterSeconds",
        "timeseries",
    ];
    let listed = |k: &str, v: &Bson| match (k, v) {
        (_, Bson::Null) => false,
        // An empty validator is how a removed one is kept.
        ("validator" | "storageEngine", Bson::Document(d)) => !d.is_empty(),
        // `indexOptionDefaults: {storageEngine: {}}` is listed; one with no
        // `storageEngine` in it is not (measured 8.2.11, 2026-11-25).
        ("indexOptionDefaults", Bson::Document(d)) => {
            matches!(d.get("storageEngine"), Some(Bson::Document(_)))
        }
        ("changeStreamPreAndPostImages", Bson::Document(d)) => {
            d.get("enabled") != Some(&Bson::Boolean(false))
        }
        ("collation", Bson::Document(d)) => d.get_str("locale") != Ok("simple"),
        _ => true,
    };
    let known = ORDER.iter().filter_map(|k| own.get(k).map(|v| (*k, v)));
    let rest = own
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .filter(|(k, _)| !ORDER.contains(k));
    let mut out = Document::new();
    for (k, v) in known.chain(rest) {
        if !listed(k, v) {
            continue;
        }
        // mongod keeps `size` and `max` as int32 where they fit; a driver
        // may have sent an int64.
        let v = match (k, v) {
            ("size" | "max", Bson::Int64(n)) => {
                i32::try_from(*n).map_or(Bson::Int64(*n), Bson::Int32)
            }
            _ => v.clone(),
        };
        out.insert(k, v);
    }
    out
}

/// The time-series collection's own options from the catalog options
/// mongod keeps for its `system.buckets.<name>` (the inverse of
/// [`buckets_catalog_options`]): `(collection, buckets)`, the collection's
/// `expireAfterSeconds` and `timeseries`, and what the buckets collection
/// keeps of its own (`uuid`, `clusteredIndex: true` and any option mongod
/// does not derive from the collection's). `None` when `catalog` holds no
/// `timeseries`.
pub fn split_buckets_catalog_options(catalog: &Document) -> Option<(Document, Document)> {
    let ts = catalog.get_document("timeseries").ok()?;
    let mut collection = Document::new();
    if let Some(expire) = catalog.get("expireAfterSeconds") {
        collection.insert("expireAfterSeconds", expire.clone());
    }
    collection.insert("timeseries", ts.clone());
    let mut buckets = Document::new();
    if let Some(uuid) = catalog.get("uuid") {
        buckets.insert("uuid", uuid.clone());
    }
    buckets.insert("clusteredIndex", true);
    for (k, v) in catalog {
        if !matches!(
            k.as_str(),
            "uuid" | "validator" | "clusteredIndex" | "expireAfterSeconds" | "timeseries"
        ) {
            buckets.insert(k.clone(), v.clone());
        }
    }
    Some((collection, buckets))
}

/// The `bucketMaxSpanSeconds` mongod gives a granularity.
pub fn default_span(granularity: &str) -> i32 {
    match granularity {
        "minutes" => 86400,
        "hours" => 2592000,
        _ => 3600,
    }
}

/// The `timeseries` options mongod stores: a custom bucket span when one is
/// given without a granularity, else the granularity and its span.
pub fn stored_timeseries(
    time: &str,
    meta: Option<&str>,
    gran: Option<&str>,
    span: Option<i64>,
) -> Document {
    let mut out = doc! { "timeField": time };
    if let Some(meta) = meta {
        out.insert("metaField", meta);
    }
    match span {
        Some(span) if gran.is_none() => {
            out.insert("bucketRoundingSeconds", span as i32);
            out.insert("bucketMaxSpanSeconds", span as i32);
        }
        _ => {
            let g = gran.unwrap_or("seconds");
            out.insert("granularity", g);
            out.insert("bucketMaxSpanSeconds", default_span(g));
        }
    }
    out
}

/// The `timeseries` options that the (already validated) change `change` of
/// a `collMod`, as the command and its oplog entry give it, makes of
/// `current` (RM-740).
pub fn changed_timeseries(current: &Document, change: &Document) -> Document {
    let time = current.get_str("timeField").unwrap_or_default();
    let meta = current.get_str("metaField").ok();
    if let Ok(gran) = change.get_str("granularity") {
        return stored_timeseries(time, meta, Some(gran), None);
    }
    let span = match change.get("bucketMaxSpanSeconds") {
        Some(Bson::Int32(n)) => Some(i64::from(*n)),
        Some(Bson::Int64(n)) => Some(*n),
        Some(Bson::Double(n)) => Some(*n as i64),
        _ => None,
    };
    match span {
        Some(_) => stored_timeseries(time, meta, None, span),
        None => current.clone(),
    }
}

/// The option under which the registry keeps, beside a time-series
/// collection's index, the spec it was asked for with: what mongod keeps as
/// `originalSpec` in the index on the buckets. Empty for an index given on the
/// buckets with a partial filter: the filter is theirs, not the collection's.
pub const TS_ORIGINAL_SPEC: &str = "timeseriesOriginalSpec";

/// The spec of an index of a time-series collection with the `timeseries`
/// options `ts`, from the spec mongod 8.2.11 keeps for it on the buckets
/// (`bucket_spec`): the key and partial filter of its `originalSpec`, which is
/// kept as [`TS_ORIGINAL_SPEC`], when it has one,
/// else the spec with the key on the collection's fields -- `meta` is the
/// meta field, a bound pair `control.min.f` / `control.max.f` (reversed for
/// a descending key) is `f`, and a TTL index's `control.min.<time>` is the
/// time field. `None` for a key no collection key gives.
pub fn collection_index_spec(bucket_spec: &Document, ts: &Document) -> Option<Document> {
    if let Ok(original) = bucket_spec.get_document("originalSpec") {
        let mut out = Document::new();
        for (k, v) in bucket_spec.iter().filter(|(k, _)| *k != "originalSpec") {
            let asked = matches!(k.as_str(), "key" | "partialFilterExpression")
                .then(|| original.get(k))
                .flatten();
            out.insert(k.clone(), asked.unwrap_or(v).clone());
        }
        out.insert(TS_ORIGINAL_SPEC, original.clone());
        return Some(out);
    }
    let key = bucket_spec.get_document("key").ok()?;
    let time = ts.get_str("timeField").ok()?;
    let meta = ts.get_str("metaField").ok();
    let mut out_key = Document::new();
    let ttl_field = format!("control.min.{time}");
    if bucket_spec.contains_key("expireAfterSeconds")
        && key.len() == 1
        && key.keys().next() == Some(&ttl_field)
    {
        out_key.insert(time, key.values().next()?.clone());
    } else {
        let mut fields = key.iter();
        while let Some((field, direction)) = fields.next() {
            if let Some(rest) = field.strip_prefix("meta") {
                if rest.is_empty() || rest.starts_with('.') {
                    out_key.insert(format!("{}{rest}", meta?), direction.clone());
                    continue;
                }
            }
            let descending = match direction {
                Bson::Int32(n) => *n < 0,
                Bson::Int64(n) => *n < 0,
                Bson::Double(d) => *d < 0.0,
                _ => return None,
            };
            let (first, second) = if descending {
                ("max", "min")
            } else {
                ("min", "max")
            };
            let name = field.strip_prefix(&format!("control.{first}.") as &str)?;
            let (pair, pair_direction) = fields.next()?;
            if pair.strip_prefix(&format!("control.{second}.") as &str) != Some(name)
                || pair_direction != direction
            {
                return None;
            }
            out_key.insert(name, direction.clone());
        }
    }
    let mut out = Document::new();
    for (k, v) in bucket_spec {
        if k == "key" {
            out.insert("key", out_key.clone());
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    if bucket_spec.contains_key("partialFilterExpression") {
        out.insert(TS_ORIGINAL_SPEC, Document::new());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_are_mongods() {
        let view = doc! {"viewOn": "c", "viewPipeline": [{"$match": {"a": 1}}]};
        assert_eq!(
            view_definition("app", "v1", &view),
            Some(doc! {"_id": "app.v1", "viewOn": "c", "pipeline": [{"$match": {"a": 1}}]})
        );
        let ts = doc! {"timeseries": {"timeField": "t", "metaField": "m",
        "granularity": "seconds", "bucketMaxSpanSeconds": 3600}};
        assert_eq!(
            view_definition("app", "ts", &ts),
            Some(
                doc! {"_id": "app.ts", "viewOn": "system.buckets.ts", "pipeline": [
                {"$_internalUnpackBucket": {"timeField": "t", "metaField": "m",
                    "bucketMaxSpanSeconds": 3600}}]}
            )
        );
        assert_eq!(view_definition("app", "c", &doc! {}), None);
    }

    #[test]
    fn buckets_options_split_back() {
        let own = doc! {"uuid": 1, "clusteredIndex": true};
        let ts = doc! {"expireAfterSeconds": 60_i64, "timeseries": {"timeField": "t"}};
        let catalog = buckets_catalog_options(&own, &ts).unwrap();
        assert_eq!(split_buckets_catalog_options(&catalog), Some((ts, own)));
    }

    #[test]
    fn a_ttl_turned_off_is_no_catalog_option() {
        let ts = doc! {"expireAfterSeconds": Bson::Null, "timeseries": {"timeField": "t"}};
        let out = buckets_catalog_options(&doc! {}, &ts).unwrap();
        assert!(!out.contains_key("expireAfterSeconds"), "{out:?}");
    }

    #[test]
    fn timeseries_changes_as_logged() {
        let now = stored_timeseries("t", Some("m"), None, None);
        assert_eq!(
            changed_timeseries(&now, &doc! {"granularity": "minutes"}),
            doc! {"timeField": "t", "metaField": "m", "granularity": "minutes",
            "bucketMaxSpanSeconds": 86400}
        );
        let span = doc! {"bucketRoundingSeconds": 100000, "bucketMaxSpanSeconds": 100000};
        assert_eq!(
            changed_timeseries(&now, &span),
            doc! {"timeField": "t", "metaField": "m", "bucketRoundingSeconds": 100000,
            "bucketMaxSpanSeconds": 100000}
        );
        assert_eq!(changed_timeseries(&now, &doc! {}), now);
    }

    #[test]
    fn index_specs_on_the_collection() {
        let ts = doc! {"timeField": "t", "metaField": "m"};
        let spec = doc! {"v": 2, "key": {"meta": 1, "control.min.t": 1, "control.max.t": 1},
        "name": "m_1_t_1"};
        assert_eq!(
            collection_index_spec(&spec, &ts),
            Some(doc! {"v": 2, "key": {"m": 1, "t": 1}, "name": "m_1_t_1"})
        );
        let desc = doc! {"key": {"meta.a": -1, "control.max.v": -1, "control.min.v": -1}};
        assert_eq!(
            collection_index_spec(&desc, &ts),
            Some(doc! {"key": {"m.a": -1, "v": -1}})
        );
        let ttl = doc! {"key": {"control.min.t": 1}, "expireAfterSeconds": 5};
        assert_eq!(
            collection_index_spec(&ttl, &ts),
            Some(doc! {"key": {"t": 1}, "expireAfterSeconds": 5})
        );
        assert_eq!(
            collection_index_spec(&doc! {"key": {"control.min.t": 1}}, &ts),
            None
        );
    }

    #[test]
    fn index_specs_keep_what_was_asked_for() {
        let ts = doc! {"timeField": "t", "metaField": "m"};
        let original = doc! {"key": {"v": 1}, "name": "p", "v": 2,
        "partialFilterExpression": {"v": {"$gt": 1}}};
        let spec = doc! {"v": 2, "hidden": true, "name": "p", "originalSpec": original.clone(),
        "key": {"control.min.v": 1, "control.max.v": 1},
        "partialFilterExpression": {"control.max.v": {"$_internalExprGt": 1}}};
        assert_eq!(
            collection_index_spec(&spec, &ts),
            Some(doc! {"v": 2, "hidden": true, "name": "p", "key": {"v": 1},
            "partialFilterExpression": {"v": {"$gt": 1}}, TS_ORIGINAL_SPEC: original})
        );
    }

    #[test]
    fn buckets_options_in_mongods_order() {
        let own = doc! {"clusteredIndex": true, "uuid": 1};
        let ts = doc! {"expireAfterSeconds": 60_i64, "timeseries": {"timeField": "t"}};
        let out = buckets_catalog_options(&own, &ts).unwrap();
        assert_eq!(
            out.keys().collect::<Vec<_>>(),
            [
                "uuid",
                "validator",
                "clusteredIndex",
                "expireAfterSeconds",
                "timeseries"
            ]
        );
    }
}
