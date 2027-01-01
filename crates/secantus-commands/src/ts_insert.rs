//! Inserts into a time-series collection: the store under
//! `secantus_core::tsbuckets`, which decides what bucket each measurement
//! goes into and keeps the open ones in memory.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use bson::oid::ObjectId;
use bson::{doc, Bson, Document};
use secantus_core::tsbuckets::{
    stamp_of, Buckets, Counters, Disk, RowError, Series, Settings, Stamp, Stored, Written,
};

use crate::storage::Storage;
use crate::ts_buckets::Layout;
use crate::CommandError;

/// What the server keeps in memory about its time-series collections. A
/// restart starts it empty.
#[derive(Default)]
pub struct OpenBuckets {
    buckets: Buckets,
    /// The collections (by UUID) known to hold a bucket whose `_id` does not
    /// sort by its time: one before 1970 or after January 2038. It stays so
    /// when the bucket goes (measured 8.2.11, 2026-12-29).
    extended: Mutex<HashSet<Vec<u8>>>,
}

impl OpenBuckets {
    pub fn new() -> OpenBuckets {
        OpenBuckets::default()
    }

    pub(crate) fn is_extended(&self, uuid: &[u8]) -> bool {
        let set = self.extended.lock().unwrap_or_else(PoisonError::into_inner);
        set.contains(uuid)
    }

    pub(crate) fn set_extended(&self, uuid: &[u8]) {
        let mut set = self.extended.lock().unwrap_or_else(PoisonError::into_inner);
        if !set.contains(uuid) {
            set.insert(uuid.to_vec());
        }
    }

    /// The collection is gone.
    pub(crate) fn forget(&self, uuid: &[u8]) {
        self.buckets.forget_collection(uuid);
        let mut set = self.extended.lock().unwrap_or_else(PoisonError::into_inner);
        set.remove(uuid);
    }

    /// A whole database's collections are gone at once, which the catalog
    /// counts as one clear.
    pub(crate) fn forget_database(&self, uuids: &[Vec<u8>]) {
        self.buckets
            .forget_database(uuids.iter().map(Vec::as_slice));
        let mut set = self.extended.lock().unwrap_or_else(PoisonError::into_inner);
        for uuid in uuids {
            set.remove(uuid);
        }
    }

    /// A bucket is written or deleted by something other than an insert.
    pub(crate) fn changed(&self, uuid: &[u8], id: &ObjectId) {
        self.buckets.changed(uuid, id);
    }

    /// What `collStats` reports for one collection.
    pub(crate) fn counters(&self, uuid: &[u8]) -> Counters {
        self.buckets.collection_counters(uuid)
    }

    /// `serverStatus`'s `bucketCatalog`; `None` while it holds nothing.
    pub(crate) fn server_section(&self) -> Option<Document> {
        self.buckets.server_section()
    }
}

/// When idle buckets are dropped from memory: the server parameters
/// `timeseriesIdleBucketExpiryMemoryUsageThreshold` and
/// `timeseriesIdleBucketExpiryMaxCountPerAttempt`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Expiry {
    pub threshold: i64,
    pub max_count: i64,
}

impl Default for Expiry {
    fn default() -> Self {
        Expiry {
            threshold: 5,
            max_count: 3,
        }
    }
}

/// The time-series collection written to.
pub(crate) struct Target<'a> {
    pub storage: &'a dyn Storage,
    pub db: &'a str,
    pub coll: &'a str,
    pub layout: &'a Layout,
    pub expiry: Expiry,
}

/// Why a measurement that holds code with a scope is refused, the metaField
/// aside: no column takes one.
pub(crate) const NO_CODE_WITH_SCOPE: &str = "CodeWScope is not a valid BSONColumn element type";

pub(crate) fn has_code_with_scope(row: &Document, meta: Option<&str>) -> bool {
    row.iter()
        .any(|(k, v)| matches!(v, Bson::JavaScriptCodeWithScope(_)) && meta != Some(k.as_str()))
}

/// How the measurements of one command are taken.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Manner {
    pub ordered: bool,
    /// Each on its own: an ordered command that holds one that is refused.
    pub one_by_one: bool,
}

/// Insert `rows`, each with its index in the command. What was not written,
/// and why; an error that fails the whole command is an `Err`. `places`: the
/// command's own place of each index, where those are not the same.
pub(crate) fn insert(
    open: &OpenBuckets,
    target: &Target<'_>,
    rows: Vec<(usize, Document)>,
    places: &[usize],
    manner: Manner,
    validator: Option<&Document>,
) -> Result<Vec<RowError>, CommandError> {
    let ns = crate::ts_store::buckets_ns(target.coll);
    let uuid = target
        .storage
        .collection_uuid(target.db, &ns)
        .map_err(crate::util::command_error)?;
    let layout = target.layout;
    let sorts_by_time = |(_, row): &(usize, Document)| {
        let start = layout.time_of(row).div_euclid(layout.rounding_ms) * layout.rounding_ms;
        (0..=0x7FFF_FFFF).contains(&start.div_euclid(1000))
    };
    if !rows.iter().all(sorts_by_time) {
        open.set_extended(&uuid);
    }
    let settings = Settings {
        expiry_threshold: target.expiry.threshold,
        expiry_attempts: target.expiry.max_count,
        cache_bytes: i64::try_from(target.storage.storage_cache_bytes()).unwrap_or(i64::MAX),
        // Of what this process was given, if that is less.
        machine_bytes: crate::hostinfo::mem_size_mb()
            .map_or(i64::MAX, |mb| mb.saturating_mul(1024 * 1024))
            .min(
                secantus_core::process_memory::given()
                    .map_or(i64::MAX, |bytes| i64::try_from(bytes).unwrap_or(i64::MAX)),
            ),
        ..Settings::default()
    };
    let series = Series {
        id: &uuid,
        time: &layout.time,
        meta: layout.meta.as_deref(),
        span_ms: layout.span_ms,
        rounding_ms: layout.rounding_ms,
        validator,
    };
    let disk = Store {
        target,
        ns,
        places,
        index: Default::default(),
    };
    let refused = open.buckets.insert(
        &series,
        &settings,
        &disk,
        rows,
        manner.ordered,
        manner.one_by_one,
    );
    let refused = refused.or_else(|e| Err(disk.gone(&uuid)?.unwrap_or(e)))?;
    // The one refusal that is the whole command's.
    match refused.first() {
        Some(e) if e.code == DURATION_OVERFLOW || e.code == INVALID_BUCKET_VERSION => {
            Err(target.failed(e.code, &e.message))
        }
        _ => Ok(refused),
    }
}

const DURATION_OVERFLOW: i32 = 159;
/// A stored bucket a reopen query found whose `control.version` has no layout:
/// the whole insert fails over it, as `mongod` does.
const INVALID_BUCKET_VERSION: i32 = 6540602;
const DUPLICATE_KEY: i32 = 11000;

impl Target<'_> {
    /// An error of the whole insert.
    fn failed(&self, code: i32, message: &str) -> CommandError {
        CommandError::new(
            code,
            crate::util::error_code_name(code),
            format!(
                "{}{}.{} :: caused by :: {message}",
                crate::crud::TS_INSERT_FAILED,
                self.db,
                self.coll
            ),
        )
    }
}

/// The collection's stored buckets.
struct Store<'a> {
    target: &'a Target<'a>,
    ns: String,
    /// The place in the command of each measurement handed to the insert.
    places: &'a [usize],
    /// The index [`Disk::candidates`] reads by ([`Disk::has_query_index`]).
    index: std::cell::RefCell<Option<String>>,
}

impl Drop for Store<'_> {
    /// However the insert ended, the thread's next write names no
    /// measurement of it.
    fn drop(&mut self) {
        self.target.storage.set_bucket_positions(Vec::new());
    }
}

impl Store<'_> {
    fn find(&self, filter: &Document) -> Result<Vec<Stored>, CommandError> {
        let rows = self
            .target
            .storage
            .find(self.target.db, &self.ns, filter, None, None)
            .map_err(crate::util::command_error)?;
        rows.iter()
            .map(|raw| {
                let bucket = secantus_core::bsondoc::from_bytes(&raw[..])
                    .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
                Ok(Stored {
                    bucket,
                    stamp: stamp_of(raw),
                })
            })
            .collect()
    }

    /// The error of an insert whose collection was dropped meanwhile, when
    /// that is what happened (measured 8.2.11, 2026-12-30).
    fn gone(&self, uuid: &[u8]) -> Result<Option<CommandError>, CommandError> {
        let Target { storage, db, .. } = self.target;
        let there = storage
            .collection_exists(db, &self.ns)
            .map_err(crate::util::command_error)?
            && storage
                .collection_uuid(db, &self.ns)
                .is_ok_and(|now| now == uuid);
        Ok((!there).then(|| {
            self.target.failed(
                8555700,
                "Catalog changed during operation, could not find time series buckets \
                 collection for write",
            )
        }))
    }

    /// A stored bucket that would be reopened has a version there is a
    /// layout for, or the insert fails (measured 8.2.11, 2026-12-29).
    fn check_version(&self, bucket: &Document) -> Result<(), CommandError> {
        let version = bucket
            .get_document("control")
            .ok()
            .and_then(|c| c.get("version"));
        let known = match version {
            Some(Bson::Double(d)) => [1.0, 2.0, 3.0].contains(d),
            Some(v) => matches!(crate::util::as_i64(v), Some(1..=3)),
            None => false,
        };
        if known {
            return Ok(());
        }
        Err(self.target.failed(6540602, "Invalid bucket version"))
    }
}

fn bytes_of(bucket: &Document) -> Result<Vec<u8>, CommandError> {
    crate::bsondoc::to_vec(bucket).map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))
}

impl Disk for Store<'_> {
    type Error = CommandError;

    fn by_id(&self, id: &ObjectId) -> Result<Option<Stored>, CommandError> {
        let found = self.find(&doc! { "_id": *id })?.pop();
        if let Some(stored) = &found {
            self.check_version(&stored.bucket)?;
        }
        Ok(found)
    }

    /// A whole index whose key starts with the metaField, when there is one,
    /// and the time.
    fn has_query_index(&self) -> Result<bool, CommandError> {
        let Target {
            storage,
            db,
            coll,
            layout,
            ..
        } = self.target;
        let mut wanted = Vec::new();
        wanted.extend(layout.meta.is_some().then(|| "meta".to_string()));
        wanted.push(format!("control.min.{}", layout.time));
        let indexes = storage
            .list_indexes(db, coll)
            .map_err(crate::util::command_error)?;
        let found = indexes.iter().find(|spec| {
            let partial = spec.get_document("partialFilterExpression");
            let Ok(key) = spec.get_document("key") else {
                return false;
            };
            let key = crate::ts_buckets::bucket_key(key, layout);
            partial.map_or(true, |filter| filter.is_empty())
                && key.keys().take(wanted.len()).eq(wanted.iter())
        });
        *self.index.borrow_mut() = found.and_then(|s| Some(s.get_str("name").ok()?.to_string()));
        Ok(found.is_some())
    }

    fn candidates(
        &self,
        meta: Option<&Bson>,
        after: i64,
        up_to: i64,
    ) -> Result<Vec<Stored>, CommandError> {
        // mongod reads them by the index, which counts a use of it (8.2.11).
        if let Some(index) = self.index.borrow().clone() {
            let Target {
                storage, db, coll, ..
            } = self.target;
            crate::explain::order::note_index_use(*storage, db, coll, vec![index]);
            crate::operator_counters::bucket_search(meta.is_some());
        }
        let time = &self.target.layout.time;
        let meta = match meta {
            Some(meta) => doc! { "$eq": meta.clone() },
            None => doc! { "$exists": false },
        };
        let mut filter = doc! { "meta": meta };
        filter.insert(
            format!("control.min.{time}"),
            doc! {
                "$gt": bson::DateTime::from_millis(after),
                "$lte": bson::DateTime::from_millis(up_to),
            },
        );
        filter.insert("control.closed", doc! { "$ne": true });
        let mut found = self.find(&filter)?;
        // In the index's order, whose first is the one asked for.
        let end = |stored: &Stored, side: &str| {
            let control = stored.bucket.get_document("control").ok()?;
            control
                .get_document(side)
                .ok()?
                .get_datetime(time)
                .ok()
                .copied()
        };
        found.sort_by_cached_key(|stored| {
            let id = stored.bucket.get_object_id("_id").ok();
            (end(stored, "min"), end(stored, "max"), id)
        });
        // A candidate whose version has no layout is examined by the engine
        // (counted as queried) and then fails the insert there, so the query
        // is not refused here before it is counted.
        Ok(found)
    }

    /// A retryable insert's entry for a bucket names the statements of the
    /// measurements it adds.
    fn adds(&self, mut rows: Vec<usize>) {
        rows.sort_unstable();
        let place = |row: usize| self.places.get(row).copied().unwrap_or(row);
        let rows = rows.into_iter().map(place).collect();
        self.target.storage.set_bucket_positions(rows);
    }

    fn insert(&self, bucket: &Document) -> Result<Written, CommandError> {
        let bytes = bytes_of(bucket)?;
        let stamp = stamp_of(&bytes);
        let inserted = self
            .target
            .storage
            .insert(self.target.db, &self.ns, vec![bytes], true);
        self.target.storage.set_bucket_positions(Vec::new());
        let (_, errors) = inserted.map_err(crate::util::command_error)?;
        let Some(error) = errors.first() else {
            crate::session::keep_bucket_row(self.target.storage);
            return Ok(Written::Done(stamp));
        };
        let code = error.get_i32("code").unwrap_or(8);
        if code == DUPLICATE_KEY {
            return Ok(Written::Gone);
        }
        let message = error.get_str("errmsg").unwrap_or("bucket write failed");
        Ok(Written::Refused {
            code,
            message: message.to_string(),
        })
    }

    fn replace(&self, bucket: &Document, stamp: Stamp) -> Result<Written, CommandError> {
        let Some(id) = bucket.get("_id") else {
            return Ok(Written::Gone);
        };
        let Some(held) = self.find(&doc! { "_id": id.clone() })?.pop() else {
            return Ok(Written::Gone);
        };
        if held.stamp != stamp {
            return Ok(Written::Gone);
        }
        // The write's own filter asks for all that was read just now, so one
        // that came between leaves nothing to match.
        let mut filter = doc! { "_id": id.clone() };
        for (name, value) in held.bucket.iter().filter(|(name, _)| *name != "_id") {
            filter.insert(name.clone(), doc! { "$eq": value.clone() });
        }
        let outcome = self.target.storage.update_matching(
            self.target.db,
            &self.ns,
            &filter,
            bucket,
            false,
            false,
        );
        self.target.storage.set_bucket_positions(Vec::new());
        if outcome.map_err(crate::util::command_error)?.matched == 0 {
            return Ok(Written::Gone);
        }
        crate::session::keep_bucket_row(self.target.storage);
        Ok(Written::Done(stamp_of(&bytes_of(bucket)?)))
    }
}
