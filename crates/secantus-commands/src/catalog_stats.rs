//! `serverStatus`'s `catalogStats` and `indexStats`: how many collections
//! and views of each kind the server holds, how many indexes of each kind,
//! and how often plans have read an index of that kind (mongod 8.2.11,
//! measured 2026-12-31).
//!
//! The counts are read from the catalog once and kept until it changes
//! (`Storage::catalog_generation`): the diagnostic data collector runs
//! `serverStatus` every second, whatever the catalog holds.

use std::collections::HashMap;
use std::sync::Mutex;

use bson::{doc, Bson, Document};

use crate::storage::{Storage, StorageError};

/// The kinds of index `indexStats.features` lists, in its order. An index
/// is of each one that says something true of it.
const FEATURES: [&str; 16] = [
    "2d",
    "2dsphere",
    "2dsphere_bucket",
    "collation",
    "compound",
    "hashed",
    "id",
    "normal",
    "partial",
    "prepareUnique",
    "single",
    "sparse",
    "text",
    "ttl",
    "unique",
    "wildcard",
];

/// The number of kinds of index counted.
pub const INDEX_FEATURES: usize = FEATURES.len();

/// The kinds an index is of, one bit for each of [`FEATURES`].
pub type Features = u16;

/// The databases whose collections mongod counts as its own, and whose
/// indexes it does not count.
fn internal_db(db: &str) -> bool {
    matches!(db, "admin" | "config" | "local")
}

/// The kinds of the index `spec` (a `listIndexes` entry) of a collection of
/// `db`: none for an index mongod does not count.
fn index_features(db: &str, spec: &Document) -> Features {
    let bit = |name: &str| match FEATURES.iter().position(|f| *f == name) {
        Some(at) => 1 << at,
        None => 0,
    };
    let Ok(key) = spec.get_document("key") else {
        return 0;
    };
    if internal_db(db) {
        return 0;
    }
    if key.len() == 1 && key.get("_id").is_some_and(|v| v.as_str().is_none()) {
        return bit("id");
    }
    let plugin = key.values().find_map(Bson::as_str);
    let wildcard = key.keys().any(|k| k == "$**" || k.ends_with(".$**"));
    let mut found = match plugin {
        Some(kind) => bit(kind),
        None if wildcard => bit("wildcard"),
        None => bit("normal"),
    };
    // A text index's own two fields stand for the ones it was made over.
    let fields = key.keys().filter(|k| *k != "_ftsx").count();
    found |= bit(if fields > 1 { "compound" } else { "single" });
    for (option, kind) in [
        ("collation", "collation"),
        ("partialFilterExpression", "partial"),
        ("expireAfterSeconds", "ttl"),
    ] {
        if spec.contains_key(option) {
            found |= bit(kind);
        }
    }
    for option in ["prepareUnique", "sparse", "unique"] {
        if spec.get(option).is_some_and(crate::util::true_value) {
            found |= bit(option);
        }
    }
    found
}

/// The indexes of `db.coll` that mongod's catalog holds: a time-series
/// collection's are those of its buckets, keyed as they are there, and a
/// clustered collection has none on `_id`.
fn held_indexes(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<Vec<Document>, StorageError> {
    let base = coll.strip_prefix(crate::BUCKETS_PREFIX).unwrap_or(coll);
    if let Some(layout) = crate::ts_store::layout_of(storage, db, base) {
        return crate::ts_bucket_ns::bucket_indexes(storage, db, base, &layout).map_err(|e| {
            StorageError::WriteError {
                code: e.code,
                errmsg: e.errmsg,
                exec: false,
            }
        });
    }
    let mut specs = storage.list_indexes(db, coll)?;
    if storage
        .get_collection_options(db, coll)?
        .contains_key("clusteredIndex")
    {
        specs.retain(|s| s.get_str("name") != Ok("_id_"));
    }
    Ok(specs)
}

/// The kinds of index `name` of `db.coll`; `None` once it is gone.
pub fn features_of(storage: &dyn Storage, db: &str, coll: &str, name: &str) -> Option<Features> {
    let specs = held_indexes(storage, db, coll).ok()?;
    let spec = specs.iter().find(|s| s.get_str("name") == Ok(name))?;
    Some(index_features(db, spec))
}

/// Whether a collection's validator holds a JSON schema that encrypts
/// (client-side field level encryption).
fn encrypts(validator: &Document) -> bool {
    validator
        .iter()
        .any(|(key, value)| match (key.as_str(), value) {
            ("$jsonSchema", Bson::Document(schema)) => schema_encrypts(schema),
            ("$and" | "$or" | "$nor", Bson::Array(each)) => {
                each.iter().filter_map(Bson::as_document).any(encrypts)
            }
            _ => false,
        })
}

fn schema_encrypts(schema: &Document) -> bool {
    let any = |values: &mut dyn Iterator<Item = &Bson>| {
        values.filter_map(Bson::as_document).any(schema_encrypts)
    };
    schema
        .iter()
        .any(|(key, value)| match (key.as_str(), value) {
            ("encrypt" | "encryptMetadata", _) => true,
            ("properties" | "patternProperties" | "dependencies", Bson::Document(named)) => {
                any(&mut named.values())
            }
            ("items" | "allOf" | "anyOf" | "oneOf", Bson::Array(each)) => any(&mut each.iter()),
            ("items" | "additionalItems" | "additionalProperties" | "not", Bson::Document(one)) => {
                schema_encrypts(one)
            }
            _ => false,
        })
}

/// What the catalog holds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counts {
    collections: i32,
    capped: i32,
    clustered: i32,
    timeseries: i32,
    views: i32,
    internal_collections: i32,
    internal_views: i32,
    csfle: i32,
    queryable_encryption: i32,
    system_profile: i32,
    indexes: i64,
    features: [i64; INDEX_FEATURES],
}

impl Counts {
    fn read(storage: &dyn Storage, set_member: bool) -> Result<Counts, StorageError> {
        let mut out = Counts::default();
        for db in storage.list_databases()? {
            let internal_db = internal_db(&db);
            for coll in storage.list_collections(&db)? {
                let options = storage.get_collection_options(&db, &coll)?;
                out.add(internal_db, &coll, &options);
                // A time-series collection's indexes are its buckets'.
                let counted_there = coll
                    .strip_prefix(crate::BUCKETS_PREFIX)
                    .is_some_and(|base| crate::ts_store::layout_of(storage, &db, base).is_some());
                if internal_db || options.contains_key("viewOn") || counted_there {
                    continue;
                }
                for spec in held_indexes(storage, &db, &coll)? {
                    out.indexes += 1;
                    let features = index_features(&db, &spec);
                    for (at, n) in out.features.iter_mut().enumerate() {
                        *n += i64::from(features >> at & 1);
                    }
                }
            }
        }
        // A set member's oplog has no row in the catalog here.
        if set_member && !storage.collection_exists("local", "oplog.rs")? {
            out.internal_collections += 1;
        }
        Ok(out)
    }

    fn add(&mut self, internal_db: bool, coll: &str, options: &Document) {
        let view = options.contains_key("viewOn");
        let timeseries = options.contains_key("timeseries") && !coll.starts_with("system.");
        if view || timeseries {
            match (internal_db, timeseries) {
                (true, _) => self.internal_views += 1,
                (false, true) => self.timeseries += 1,
                (false, false) => self.views += 1,
            }
            return;
        }
        if internal_db || coll.starts_with("system.") {
            self.internal_collections += 1;
            self.system_profile += i32::from(coll == "system.profile");
            return;
        }
        self.collections += 1;
        self.capped += i32::from(options.get("capped").is_some_and(crate::util::true_value));
        self.clustered += i32::from(options.contains_key("clusteredIndex"));
        self.queryable_encryption += i32::from(options.contains_key("encryptedFields"));
        self.csfle += i32::from(options.get_document("validator").is_ok_and(encrypts));
    }
}

/// The counts of each open store (as a set member, or not), and the catalog
/// generation they are of.
type Kept = HashMap<(usize, bool), (u64, Counts)>;

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

fn counts(storage: &dyn Storage, set_member: bool) -> Result<Counts, StorageError> {
    let Some(generation) = storage.catalog_generation() else {
        return Counts::read(storage, set_member);
    };
    let key = (crate::explain::order::store_address(storage), set_member);
    {
        let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, counts)) = kept.as_ref().and_then(|m| m.get(&key)) {
            if *at == generation {
                return Ok(*counts);
            }
        }
    }
    let read = Counts::read(storage, set_member)?;
    // Only a catalog that held still while it was read is worth keeping.
    if storage.catalog_generation() == Some(generation) {
        KEPT.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(key, (generation, read));
    }
    Ok(read)
}

/// `(catalogStats, indexStats)`.
pub(crate) fn sections(
    storage: &dyn Storage,
    set_member: bool,
) -> Result<(Document, Document), StorageError> {
    let c = counts(storage, set_member)?;
    let accesses = storage.index_feature_uses();
    let features: Document = FEATURES
        .iter()
        .enumerate()
        .map(|(at, name)| {
            let each = doc! { "count": c.features[at], "accesses": accesses[at] };
            (name.to_string(), Bson::Document(each))
        })
        .collect();
    Ok((
        doc! {
            "collections": c.collections,
            "capped": c.capped,
            "clustered": c.clustered,
            "timeseries": c.timeseries,
            "views": c.views,
            "internalCollections": c.internal_collections,
            "internalViews": c.internal_views,
            "csfle": c.csfle,
            "queryableEncryption": c.queryable_encryption,
            "systemProfile": c.system_profile,
        },
        doc! { "count": c.indexes, "features": features },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(db: &str, spec: Document) -> Vec<&'static str> {
        let f = index_features(db, &spec);
        (0..INDEX_FEATURES)
            .filter(|at| f >> at & 1 == 1)
            .map(|at| FEATURES[at])
            .collect()
    }

    #[test]
    fn an_index_is_of_every_kind_that_describes_it() {
        assert_eq!(names("t", doc! {"key": {"_id": 1}}), ["id"]);
        assert_eq!(
            names("t", doc! {"key": {"_id": "hashed"}}),
            ["hashed", "single"]
        );
        assert_eq!(
            names("t", doc! {"key": {"x": 1, "_fts": "text", "_ftsx": 1}}),
            ["compound", "text"]
        );
        assert_eq!(
            names("t", doc! {"key": {"_fts": "text", "_ftsx": 1}}),
            ["single", "text"]
        );
        assert_eq!(
            names("t", doc! {"key": {"a.$**": 1}, "sparse": false}),
            ["single", "wildcard"]
        );
        assert_eq!(
            names(
                "t",
                doc! {"key": {"a": 1}, "unique": true, "expireAfterSeconds": 3}
            ),
            ["normal", "single", "ttl", "unique"]
        );
        assert!(names("local", doc! {"key": {"a": 1}}).is_empty());
    }

    #[test]
    fn only_a_schema_keyword_encrypts() {
        let schema = |s: Document| encrypts(&doc! {"$jsonSchema": s});
        assert!(schema(
            doc! {"properties": {"a": {"properties": {"b": {"encrypt": {}}}}}}
        ));
        assert!(!schema(
            doc! {"properties": {"encrypt": {"bsonType": "int"}}}
        ));
        assert!(!encrypts(&doc! {"encrypt": 1}));
    }
}
