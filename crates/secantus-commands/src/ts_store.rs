//! A time-series collection as `mongod` stores it: bucket documents in
//! `system.buckets.<name>`, each data field a compressed column, and the
//! collection itself a view that unpacks them.
//!
//! The collection's own catalog entry keeps its options (`timeseries`,
//! `expireAfterSeconds`); its measurements are only ever in the buckets.
//! Reads unpack the buckets in their `_id` order (the bucket collection is
//! clustered by `_id`, whose timestamp is the window's start), skipping the
//! buckets the bucket-level filter rules out; writes go through the bucket
//! catalog (`bucket_catalog`).

use bson::spec::BinarySubtype;
use bson::{doc, Bson, Document};
use secantus_core::bsoncolumn::DecodeError;
use secantus_core::collation::Collation;
use secantus_core::vars::Vars;

use crate::storage::Storage;
use crate::ts_buckets::{Layout, BUCKETS_PREFIX};
use crate::CommandError;

/// The bucket namespace of time-series collection `coll`.
pub(crate) fn buckets_ns(coll: &str) -> String {
    format!("{BUCKETS_PREFIX}{coll}")
}

/// The layout of `db.coll` when it is a time-series collection.
pub(crate) fn layout_of(storage: &dyn Storage, db: &str, coll: &str) -> Option<Layout> {
    storage
        .get_collection_options(db, coll)
        .ok()
        .as_ref()
        .and_then(Layout::of)
}

fn decode(raw: &[u8]) -> Result<Document, CommandError> {
    secantus_core::bsondoc::from_bytes(raw)
        .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))
}

fn encode(doc: &Document) -> Result<Vec<u8>, CommandError> {
    crate::bsondoc::to_vec(doc).map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))
}

/// The options the bucket collection is created with: clustered by `_id`,
/// as `mongod` creates it. What `listCollections` shows for it is built
/// from the time-series collection's own options (`admin`).
pub(crate) fn bucket_collection_options() -> Document {
    doc! { "clusteredIndex": true }
}

/// Create the bucket collection of time-series collection `db.coll`.
pub(crate) fn create_buckets(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<(), CommandError> {
    storage
        .create_collection_with_options(db, &buckets_ns(coll), &bucket_collection_options())
        .map_err(crate::util::command_error)?;
    Ok(())
}

/// Whether `db.coll` holds dates its buckets' `_id`s do not order: a bucket
/// that starts before 1970, or after January 2038, where the ObjectId's
/// seconds have their high bit set. mongod keeps this as a flag of the
/// collection in memory (`requiresTimeseriesExtendedRangeSupport`), found at
/// startup from the last bucket and set by a write; it stays set when the
/// bucket goes (measured 8.2.11, 2026-12-29). The last bucket is read here
/// each time, so no way of writing one can leave the flag behind.
pub(crate) fn extended_range(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<bool, CommandError> {
    let ns = buckets_ns(coll);
    if !storage
        .collection_exists(db, &ns)
        .map_err(crate::util::command_error)?
    {
        return Ok(false);
    }
    let uuid = storage
        .collection_uuid(db, &ns)
        .map_err(crate::util::command_error)?;
    let catalog = storage.bucket_catalog();
    if catalog.is_some_and(|c| c.is_extended(&uuid)) {
        return Ok(true);
    }
    let last = match storage
        .records_after(db, &ns, None, 1, true)
        .map_err(crate::util::command_error)?
    {
        Some(rows) => rows.into_iter().next().map(|(_, raw)| raw),
        None => stored_bucket_bytes(storage, db, coll)?.pop(),
    };
    let extended = match last {
        Some(raw) => {
            matches!(decode(&raw)?.get("_id"), Some(Bson::ObjectId(o)) if o.bytes()[0] >= 0x80)
        }
        None => false,
    };
    if extended {
        if let Some(c) = catalog {
            c.set_extended(&uuid);
        }
    }
    Ok(extended)
}

/// The stored bucket documents of `db.coll`, as bytes, in `_id` order.
pub(crate) fn stored_bucket_bytes(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<Vec<Vec<u8>>, CommandError> {
    let ns = buckets_ns(coll);
    if !storage
        .collection_exists(db, &ns)
        .map_err(crate::util::command_error)?
    {
        return Ok(Vec::new());
    }
    let mut rows = storage
        .find(db, &ns, &Document::new(), None, None)
        .map_err(crate::util::command_error)?;
    // Clustered by `_id`: an ObjectId's bytes sort as it does.
    let id_of = |raw: &[u8]| -> Vec<u8> {
        match decode(raw).ok().and_then(|d| d.get("_id").cloned()) {
            Some(Bson::ObjectId(o)) => o.bytes().to_vec(),
            _ => Vec::new(),
        }
    };
    let mut keyed: Vec<(Vec<u8>, Vec<u8>)> = rows.drain(..).map(|r| (id_of(&r), r)).collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(keyed.into_iter().map(|(_, r)| r).collect())
}

/// The stored bucket documents of `db.coll`, in `_id` order.
pub(crate) fn stored_buckets(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<Vec<Document>, CommandError> {
    stored_bucket_bytes(storage, db, coll)?
        .iter()
        .map(|r| decode(r))
        .collect()
}

/// A bucket's measurements, as `mongod`'s `BucketUnpacker` gives them: the
/// time field, the meta value, then the other data fields in the order the
/// bucket holds them; a skip in a column leaves the field out. They are made
/// one at a time: a bucket written by hand can stand for more of them than
/// memory holds. `ns` is the collection its errors name (measured 8.2.11,
/// 2026-12-29).
pub(crate) fn unpack(
    bucket: &Document,
    layout: &Layout,
    ns: (&str, &str),
) -> Result<Unpacked, CommandError> {
    let why = UnpackError(format!(
        "Executor error during aggregate command on namespace: {}.{} :: caused by :: ",
        ns.0, ns.1
    ));
    let version = bucket
        .get_document("control")
        .ok()
        .and_then(|c| c.get("version"))
        .and_then(crate::util::as_i64);
    if !matches!(version, Some(1..=3)) {
        return Err(why.of(5857900, "Invalid bucket version"));
    }
    let empty = || {
        let id = bucket.get("_id").map_or_else(String::new, |id| {
            format!("_id: {}", crate::bson_value_repr(id))
        });
        why.of(
            5346509,
            &format!("A bucket with _id {id} contains an empty data region"),
        )
    };
    let data = match bucket.get_document("data") {
        Ok(d) if !d.is_empty() => d,
        _ => return Err(empty()),
    };
    let Some(time) = data.get(&layout.time) else {
        return Err(why.of(
            5346700,
            "The $_internalUnpackBucket stage requires the data region to have a timeField object",
        ));
    };
    let column = |name: &str, v: &Bson| match (version, v) {
        // Uncompressed: an object, or an array, of values by row.
        (Some(1), Bson::Document(d)) => Ok(Column::Rows(
            d.iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
                .into_iter()
                .peekable(),
        )),
        (Some(1), Bson::Array(a)) => Ok(Column::Rows(
            a.iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v.clone()))
                .collect::<Vec<_>>()
                .into_iter()
                .peekable(),
        )),
        (Some(1), _) => Err(why.of(
            10065,
            &format!("invalid parameter: expected an object ({name})"),
        )),
        (_, Bson::Binary(b)) if b.subtype == BinarySubtype::Column => Ahead::new(b.bytes.clone())
            .map(|v| Column::Compressed(Box::new(v)))
            .map_err(|e| why.of(e.code, e.message)),
        _ => Err(why.of(364, "Invalid BSON type for column")),
    };
    let none = match time {
        // The rows are counted from the object's size, eleven bytes to a
        // date.
        Bson::Document(d) if version == Some(1) => encode(d)?.len() < 5 + 11,
        Bson::Binary(b) => b.bytes == [0],
        _ => false,
    };
    let time = column(&layout.time, time)?;
    if none {
        return Err(empty());
    }
    let columns = data
        .iter()
        .filter(|(name, _)| **name != layout.time)
        .map(|(name, v)| Ok((name.clone(), column(name, v)?)))
        .collect::<Result<Vec<_>, CommandError>>()?;
    Ok(Unpacked {
        time_field: layout.time.clone(),
        time,
        meta: layout.meta.clone().zip(bucket.get("meta").cloned()),
        columns,
        why,
        given: 0,
        done: false,
    })
}

/// How a bucket's errors are worded: the executor's prefix.
struct UnpackError(String);

impl UnpackError {
    fn of(&self, code: i32, message: &str) -> CommandError {
        CommandError::new(
            code,
            crate::util::error_code_name(code),
            format!("{}{message}", self.0),
        )
    }
}

/// One data field of a bucket.
enum Column {
    /// An uncompressed bucket's: values by row name.
    Rows(std::iter::Peekable<std::vec::IntoIter<(String, Bson)>>),
    Compressed(Box<Ahead>),
}

/// A compressed column read as mongod's iterator reads it: standing on a
/// value, so that taking it decodes the one after and reports what is wrong
/// with that one.
struct Ahead {
    values: secantus_core::bsoncolumn::Values<Vec<u8>>,
    at: Option<Option<secantus_core::bsoncolumn::Value>>,
}

impl Ahead {
    fn new(bytes: Vec<u8>) -> Result<Self, DecodeError> {
        let mut values = secantus_core::bsoncolumn::Values::new(bytes)?;
        let at = values.next().transpose()?;
        Ok(Ahead { values, at })
    }

    /// The value it stands on, or `None` at the end.
    fn take(&mut self) -> Result<Option<Option<secantus_core::bsoncolumn::Value>>, DecodeError> {
        let next = self.values.next().transpose()?;
        Ok(std::mem::replace(&mut self.at, next))
    }
}

/// A bucket's measurements, made as they are asked for ([`unpack`]).
pub(crate) struct Unpacked {
    time_field: String,
    time: Column,
    meta: Option<(String, Bson)>,
    columns: Vec<(String, Column)>,
    why: UnpackError,
    given: usize,
    done: bool,
}

/// How many measurements are made between checks for an interrupt: more
/// than a bucket `mongod` wrote holds, whose reads check between buckets.
const ROWS_PER_CHECK: usize = 4096;

impl Unpacked {
    fn row(&mut self) -> Result<Option<Document>, CommandError> {
        self.given += 1;
        if self.given.is_multiple_of(ROWS_PER_CHECK) {
            secantus_core::deadline::check_now()?;
        }
        let taken = |why: &UnpackError, column: &mut Ahead| {
            column.take().map_err(|e| why.of(e.code, e.message))
        };
        let (row, time) = match &mut self.time {
            Column::Rows(rows) => match rows.next() {
                Some((k, v)) => (Some(k), Some(v)),
                None => return Ok(None),
            },
            Column::Compressed(values) => match taken(&self.why, values)? {
                Some(v) => (None, v.as_ref().map(value_of).transpose()?),
                None => return Ok(None),
            },
        };
        let mut m = Document::new();
        if let Some(t) = time {
            m.insert(self.time_field.clone(), t);
        }
        if let Some((field, meta)) = &self.meta {
            m.insert(field.clone(), meta.clone());
        }
        for (name, column) in &mut self.columns {
            let v = match column {
                // Read in step with the time field: a value whose row has
                // not come yet waits for it.
                Column::Rows(rows) => rows
                    .next_if(|(k, _)| Some(k) == row.as_ref())
                    .map(|(_, v)| v),
                Column::Compressed(values) => match taken(&self.why, values)? {
                    Some(v) => v.as_ref().map(value_of).transpose()?,
                    None => {
                        return Err(self.why.of(
                            6067601,
                            "Bucket unexpectedly contained fewer values than count",
                        ))
                    }
                },
            };
            if let Some(v) = v {
                m.insert(name.clone(), v);
            }
        }
        Ok(Some(m))
    }
}

impl Iterator for Unpacked {
    type Item = Result<Document, CommandError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let row = self.row();
        self.done = !matches!(row, Ok(Some(_)));
        row.transpose()
    }
}

/// A decoded column value as BSON.
fn value_of(v: &secantus_core::bsoncolumn::Value) -> Result<Bson, CommandError> {
    v.to_bson()
        .ok_or_else(|| CommandError::new(8, "UnknownError", "an empty column value"))
}

/// The measurements of `db.coll` that `filter` matches, in `mongod`'s scan
/// order (bucket by bucket, each in the order it holds them). `backward`
/// reads the buckets last to first, each still in its own order.
pub(crate) fn measurements(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    vars: &Vars,
    collation: Option<&Collation>,
    backward: bool,
) -> Result<Vec<Document>, CommandError> {
    let Some(layout) = layout_of(storage, db, coll) else {
        return Ok(Vec::new());
    };
    let bucket_filter = crate::timeseries::read_bucket_filter(
        filter,
        &layout.time,
        layout.meta.as_deref(),
        layout.span_ms / 1000,
        extended_range(storage, db, coll)?,
    )?;
    let mut out = Vec::new();
    let mut buckets = stored_buckets(storage, db, coll)?;
    if backward {
        buckets.reverse();
    }
    for bucket in buckets {
        if !bucket_filter.is_empty() && !crate::ts_buckets::bucket_matches(&bucket, &bucket_filter)?
        {
            continue;
        }
        for m in unpack(&bucket, &layout, (db, coll))? {
            let m = m?;
            if filter.is_empty()
                || secantus_core::query::matches(&m, filter, vars, collation)
                    .map_err(match_error)?
            {
                out.push(m);
            }
        }
    }
    Ok(out)
}

/// A matcher failure as the command error `mongod` answers.
pub(crate) fn match_error(f: secantus_core::fallback::Fallback) -> CommandError {
    match f {
        secantus_core::fallback::Fallback::Mongo { code, message, .. } => {
            CommandError::new(code, crate::util::error_code_name(code), message)
        }
        _ => CommandError::new(
            2,
            "BadValue",
            "query uses a construct the Rust server does not support",
        ),
    }
}

/// Forget the buckets the catalog holds open for `db.coll`, before its
/// bucket collection is dropped. Whether it has one.
pub(crate) fn forget_buckets(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<bool, CommandError> {
    let ns = buckets_ns(coll);
    if !storage
        .collection_exists(db, &ns)
        .map_err(crate::util::command_error)?
    {
        return Ok(false);
    }
    if let (Some(catalog), Ok(uuid)) = (storage.bucket_catalog(), storage.collection_uuid(db, &ns))
    {
        catalog.clear(&uuid);
    }
    Ok(true)
}

/// Drop the bucket collection of `db.coll`, when it has one, and forget its
/// buckets.
pub(crate) fn drop_buckets(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<(), CommandError> {
    if !forget_buckets(storage, db, coll)? {
        return Ok(());
    }
    storage
        .drop_collection(db, &buckets_ns(coll))
        .map_err(crate::util::command_error)?;
    Ok(())
}

/// Insert `batches` of measurements into time-series collection `db.coll`
/// through the server's bucket catalog (a catalog of its own when the
/// store keeps none). The outcome of each measurement, by its index.
pub(crate) fn insert(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    batches: Vec<Vec<crate::bucket_catalog::Measurement>>,
    expiry: crate::bucket_catalog::Expiry,
    lax: bool,
) -> Result<std::collections::HashMap<usize, crate::bucket_catalog::Outcome>, CommandError> {
    let Some(layout) = layout_of(storage, db, coll) else {
        return Err(CommandError::new(
            26,
            "NamespaceNotFound",
            format!("{db}.{coll} is not a time-series collection"),
        ));
    };
    if !storage
        .collection_exists(db, &buckets_ns(coll))
        .map_err(crate::util::command_error)?
    {
        create_buckets(storage, db, coll)?;
    }
    let target = crate::bucket_catalog::Target {
        storage,
        db,
        coll,
        layout: &layout,
        expiry,
        lax,
    };
    let own;
    let catalog = match storage.bucket_catalog() {
        Some(c) => c,
        None => {
            own = crate::bucket_catalog::BucketCatalog::new();
            &own
        }
    };
    crate::bucket_catalog::insert(catalog, &target, batches)
}

/// Insert `docs` as one batch, failing on the first measurement that fails
/// (`$out`'s write).
pub(crate) fn insert_or_fail(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    docs: Vec<Document>,
) -> Result<(), CommandError> {
    // mongod's `$out` checks each measurement's time field as an insert
    // does, and fails the whole stage (BadValue) on the first that has no
    // date (RM-718).
    if let Some(fields) = storage
        .get_collection_options(db, coll)
        .ok()
        .and_then(|o| crate::timeseries::Fields::of(&o))
    {
        if let Some(problem) = docs
            .iter()
            .find_map(|d| crate::timeseries::measurement_problem(d, &fields))
        {
            return Err(CommandError::new(
                2,
                "BadValue",
                format!(
                    "time-series insert failed: {db}.{} :: caused by :: {problem}",
                    buckets_ns(coll)
                ),
            ));
        }
    }
    let batch = docs
        .into_iter()
        .enumerate()
        .map(|(index, doc)| crate::bucket_catalog::Measurement { index, doc })
        .collect();
    let outcomes = insert(
        storage,
        db,
        coll,
        vec![batch],
        crate::bucket_catalog::Expiry::default(),
        false,
    )?;
    let mut failed: Vec<(usize, CommandError)> = outcomes
        .into_iter()
        .filter_map(|(i, o)| o.err().map(|e| (i, e)))
        .collect();
    failed.sort_by_key(|(i, _)| *i);
    match failed.into_iter().next() {
        Some((_, mut e)) => {
            if e.code == 364 {
                e.errmsg = format!(
                    "{}{db}.{} :: caused by :: {}",
                    crate::crud::TS_INSERT_FAILED,
                    buckets_ns(coll),
                    e.errmsg
                );
            }
            Err(e)
        }
        None => Ok(()),
    }
}

/// The read `ask` describes, when it is of a time-series collection: the
/// matching measurements in scan order, which a `{$natural: -1}` hint turns
/// round, or by its sort (ties in scan order). `None` for any other collection.
pub(crate) fn find(
    storage: &dyn Storage,
    ask: &crate::explain::order::Ask,
) -> Result<Option<Vec<Vec<u8>>>, crate::storage::StorageError> {
    if layout_of(storage, ask.db, ask.coll).is_none() {
        return Ok(None);
    }
    let as_storage = |e: CommandError| crate::storage::StorageError::WriteError {
        code: e.code,
        errmsg: e.errmsg,
        exec: false,
    };
    let backward = crate::argtypes::natural_direction(ask.hint) == Some(-1);
    // A sort on the meta field alone sorts the buckets, below the
    // unpacking (RM-1043).
    // A filter on measurements is applied as they are unpacked, and the
    // sort is then of the measurements.
    if let Some(on_buckets) = ask.sort.and_then(|s| {
        let layout = layout_of(storage, ask.db, ask.coll)?;
        crate::agg_stream::matches_meta_only(
            &Bson::Document(doc! { "$match": ask.filter.clone() }),
            layout.meta.as_deref(),
        )
        .then(|| meta_sort(&layout, s))?
    }) {
        return by_meta(storage, ask, &on_buckets, backward)
            .map(Some)
            .map_err(as_storage);
    }
    let mut found = measurements(
        storage,
        ask.db,
        ask.coll,
        ask.filter,
        ask.vars,
        ask.collation,
        backward,
    )
    .map_err(as_storage)?;
    if let Some(sort) = ask.sort.filter(|s| !s.is_empty()) {
        let _active = secantus_core::collation::activate(ask.collation);
        let fields = secantus_core::aggregate::sort_fields(&Bson::Document(sort.clone()))
            .map_err(match_error)
            .map_err(as_storage)?;
        let mut keyed = Vec::with_capacity(found.len());
        for d in found {
            let key = secantus_core::aggregate::sort_key_values(&d, &fields)
                .map_err(match_error)
                .map_err(as_storage)?;
            keyed.push((key, d));
        }
        keyed.sort_by(|(a, _), (b, _)| {
            for (i, (_, reverse)) in fields.iter().enumerate() {
                let c = secantus_core::order::cmp(&a[i], &b[i]);
                let c = if *reverse { c.reverse() } else { c };
                if c != std::cmp::Ordering::Equal {
                    return c;
                }
            }
            std::cmp::Ordering::Equal
        });
        found = keyed.into_iter().map(|(_, d)| d).collect();
    }
    found
        .iter()
        .map(encode)
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
        .map_err(as_storage)
}

/// `sort` as a sort of the buckets, when it names only the meta field (or
/// fields within it): mongod 8.2.11 sorts the buckets on `meta` below
/// `$_internalUnpackBucket`, so each bucket's measurements keep their order.
pub(crate) fn meta_sort(layout: &Layout, sort: &Document) -> Option<Document> {
    let meta = layout.meta.as_deref()?;
    if sort.is_empty() {
        return None;
    }
    let mut out = Document::new();
    for (k, v) in sort {
        if matches!(v, Bson::Document(_)) {
            return None;
        }
        let rest = k.strip_prefix(meta)?;
        if !rest.is_empty() && !rest.starts_with('.') {
            return None;
        }
        out.insert(format!("meta{rest}"), v.clone());
    }
    Some(out)
}

/// The read of the buckets `ask` makes when it sorts on the meta field
/// alone ([`meta_sort`]): the buckets' namespace, the filter on them and
/// their sort, empty when the filter reaches the measurements and the sort
/// stays above the unpacking. mongod 8.2.11 plans that
/// read over the buckets, through their default index when one gives the
/// order (RM-363). `None` for any other read, a hinted one among them.
pub(crate) fn meta_sorted_buckets(
    storage: &dyn Storage,
    ask: &crate::explain::order::Ask,
) -> Option<(String, Document, Document)> {
    if ask.hint.is_some() || ask.collation.is_some() {
        return None;
    }
    let layout = layout_of(storage, ask.db, ask.coll)?;
    let on_buckets = meta_sort(&layout, ask.sort?)?;
    // A filter on measurements keeps the sort above the unpacking: mongod
    // scans the buckets in their natural order and sorts the measurements
    // (measured 2026-12-07: a COLLSCAN of 300 buckets and a SORT). An empty
    // sort here says so.
    let on_buckets = if crate::agg_stream::matches_meta_only(
        &Bson::Document(doc! { "$match": ask.filter.clone() }),
        layout.meta.as_deref(),
    ) {
        on_buckets
    } else {
        Document::new()
    };
    let filter = crate::timeseries::read_bucket_filter(
        ask.filter,
        &layout.time,
        layout.meta.as_deref(),
        layout.span_ms / 1000,
        extended_range(storage, ask.db, ask.coll).ok()?,
    )
    .ok()?;
    Some((buckets_ns(ask.coll), filter, on_buckets))
}

/// What mongod 8.2.11's plan over the buckets examines for a read
/// [`meta_sorted_buckets`] describes (measured 2026-12-07 over 300 buckets:
/// 300 keys and 300 documents through the default index, 50 under `{m:
/// {$lt: 50}}`, 5 under a `$limit: 5`), and whether it sorts in memory.
/// `None`: no such read, or one the planner cannot run.
pub(crate) fn meta_sort_counted(
    storage: &dyn Storage,
    ask: &crate::explain::order::Ask,
    after_sort: bool,
) -> Result<Option<(i64, i64)>, crate::storage::StorageError> {
    let Some((buckets, filter, sort)) = meta_sorted_buckets(storage, ask) else {
        return Ok(None);
    };
    // A filter on measurements keeps the sort above the unpacking, and a
    // `$limit` behind it limits measurements, not buckets: the plan reads
    // every bucket (measured 8.2.11, 2026-12-14: 300 of 300 for `[$match
    // {v}, $sort {m}, $limit 7, $group]`). Where that `$match` stood behind
    // the `$sort`, mongod pushes the sort into the cursor over the buckets'
    // default index and runs the `$match` over the unpacked rows, in buffers
    // of rows (16 of 300 buckets for the same with a `$group`, 32 without,
    // 48 for a `$limit` of 70): `agg_stream::time_series_read_in` counts
    // that read, so this find-shaped read is left uncounted.
    let measured = sort.is_empty();
    if measured && after_sort {
        return Ok(None);
    }
    let over = crate::explain::order::Ask {
        coll: &buckets,
        filter: &filter,
        sort: (!sort.is_empty()).then_some(&sort),
        limit: if measured { 0 } else { ask.limit },
        asked: Default::default(),
        ..*ask
    };
    Ok(
        crate::explain::order::find_counted(storage, &over, None, false, false)?
            .map(|c| (c.keys_examined, c.docs_examined)),
    )
}

/// The measurements `ask` reads, its buckets sorted by `on_buckets`
/// ([`meta_sort`]) in the order mongod's sorter leaves ties, each bucket
/// unpacked in its own order.
fn by_meta(
    storage: &dyn Storage,
    ask: &crate::explain::order::Ask,
    on_buckets: &Document,
    backward: bool,
) -> Result<Vec<Vec<u8>>, CommandError> {
    let Some(layout) = layout_of(storage, ask.db, ask.coll) else {
        return Ok(Vec::new());
    };
    let bucket_filter = crate::timeseries::read_bucket_filter(
        ask.filter,
        &layout.time,
        layout.meta.as_deref(),
        layout.span_ms / 1000,
        extended_range(storage, ask.db, ask.coll)?,
    )?;
    let mut buckets = stored_buckets(storage, ask.db, ask.coll)?;
    if backward {
        buckets.reverse();
    }
    let mut kept = Vec::with_capacity(buckets.len());
    for bucket in buckets {
        if bucket_filter.is_empty() || crate::ts_buckets::bucket_matches(&bucket, &bucket_filter)? {
            kept.push(bucket);
        }
    }
    let sizing = secantus_core::sorter::Sizing {
        made: None,
        beside: None,
        sizes: None,
        source: secantus_core::sorter::SortSource::QueryLayer,
        fields: None,
        budget: usize::MAX,
        added: None,
    };
    let sort = || {
        secantus_core::sorter::sort_documents(
            kept,
            &Bson::Document(on_buckets.clone()),
            &sizing,
            None,
        )
    };
    // Where an index of the buckets gives the order, mongod's plan sorts
    // nothing, and reports no sort (RM-363).
    let sorted = if crate::explain::order::sorts_in_memory(storage, ask) {
        sort()
    } else {
        secantus_core::memlimit::captured(sort).0
    }
    .map_err(match_error)?;
    let mut out = Vec::new();
    for bucket in sorted {
        for m in unpack(&bucket, &layout, (ask.db, ask.coll))? {
            let m = m?;
            if ask.filter.is_empty()
                || secantus_core::query::matches(&m, ask.filter, ask.vars, ask.collation)
                    .map_err(match_error)?
            {
                out.push(encode(&m)?);
            }
        }
    }
    Ok(out)
}

/// The `timeseries` section of `collStats`: the bucket namespace, how many
/// buckets it holds and their average size, then the bucket catalog's
/// execution statistics for the collection (mongod 8.2.11).
pub(crate) fn stats_section(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    buckets: i64,
    size: i64,
) -> Result<Document, CommandError> {
    let int = crate::admin::int_bson;
    let mut out = doc! {
        "bucketsNs": format!("{db}.{}", buckets_ns(coll)),
        "bucketCount": int(buckets),
        "avgBucketSize": int(if buckets > 0 { size / buckets } else { 0 }),
    };
    let stats = match (
        storage.bucket_catalog(),
        storage.collection_uuid(db, &buckets_ns(coll)),
    ) {
        (Some(catalog), Ok(uuid)) => catalog.collection_stats(&uuid),
        _ => crate::bucket_catalog::ExecutionStats::default(),
    };
    stats.append_to(&mut out);
    Ok(out)
}

/// `path` with the meta field's name as the bucket keeps it (`meta`), when
/// it is in the meta field.
fn meta_path(path: &str, meta: &str) -> Option<String> {
    let rest = path.strip_prefix(meta)?;
    (rest.is_empty() || rest.starts_with('.')).then(|| format!("meta{rest}"))
}

/// A meta-only filter as a filter on the buckets.
fn bucket_meta_filter(filter: &Document, meta: &str) -> Document {
    let mut out = Document::new();
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$and" | "$or" | "$nor", Bson::Array(parts)) => {
                let parts: Vec<Bson> = parts
                    .iter()
                    .map(|p| match p {
                        Bson::Document(d) => Bson::Document(bucket_meta_filter(d, meta)),
                        other => other.clone(),
                    })
                    .collect();
                out.insert(k.clone(), parts);
            }
            _ => match meta_path(k, meta) {
                Some(path) => {
                    out.insert(path, v.clone());
                }
                None => {
                    out.insert(k.clone(), v.clone());
                }
            },
        }
    }
    out
}

/// `update`'s one statement on a time-series collection, which mongod
/// 8.2.11 takes only as a multi update of the meta field
/// (`timeseries::update_problem` has refused the rest): an update of the
/// buckets' `meta`. Its `n` and `nModified` count measurements, not
/// buckets.
pub(crate) fn update_meta(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    statement: &Document,
    let_vars: &Vars,
    collation: Option<&Collation>,
) -> Result<(i32, i32), CommandError> {
    let Some(layout) = layout_of(storage, db, coll) else {
        return Ok((0, 0));
    };
    let Some(meta) = layout.meta.as_deref() else {
        return Ok((0, 0));
    };
    let ns = buckets_ns(coll);
    let q = statement.get_document("q").cloned().unwrap_or_default();
    let filter = bucket_meta_filter(&q, meta);
    let mut update = Document::new();
    for (op, targets) in statement.get_document("u").cloned().unwrap_or_default() {
        let Bson::Document(targets) = targets else {
            update.insert(op, targets);
            continue;
        };
        let mut moved = Document::new();
        for (path, value) in targets {
            let path = meta_path(&path, meta).unwrap_or(path);
            let value = match (op.as_str(), value) {
                ("$rename", Bson::String(to)) => Bson::String(meta_path(&to, meta).unwrap_or(to)),
                (_, v) => v,
            };
            moved.insert(path, value);
        }
        update.insert(op, moved);
    }
    let array_filters: Vec<Document> = statement
        .get_array("arrayFilters")
        .map(|a| a.iter().filter_map(Bson::as_document).cloned().collect())
        .unwrap_or_default();
    let rows = storage
        .find_collated(db, &ns, &filter, None, None, collation, let_vars)
        .map_err(crate::util::command_error)?;
    let uuid = storage.collection_uuid(db, &ns).ok();
    let (mut n, mut modified) = (0i32, 0i32);
    for raw in rows {
        let bucket = decode(&raw)?;
        let Some(Bson::ObjectId(id)) = bucket.get("_id") else {
            continue;
        };
        let count = bucket
            .get_document("control")
            .ok()
            .and_then(|c| c.get("count"))
            .and_then(crate::util::as_i64)
            .unwrap_or(0) as i32;
        if let (Some(catalog), Some(uuid)) = (storage.bucket_catalog(), &uuid) {
            catalog.clear_bucket(uuid, id);
        }
        let outcome = storage
            .update_matching_array_filters(
                db,
                &ns,
                &doc! { "_id": *id },
                &update,
                false,
                false,
                &array_filters,
                let_vars,
                collation,
                None,
                false,
                false,
            )
            .map_err(crate::util::command_error)?;
        n += count * outcome.matched as i32;
        modified += count * outcome.modified as i32;
    }
    Ok((n, modified))
}

/// The bucket document mongod writes for `measurements` (in time order)
/// when it rewrites a bucket (`makeNewDocumentForWrite`, then
/// `compressBucket`): the summaries and columns of what is left, the
/// window's start kept as `control.min.<time>`.
fn rewritten_bucket(
    id: bson::oid::ObjectId,
    meta: Option<&Bson>,
    measurements: &[Document],
    layout: &Layout,
    min_time: &Bson,
) -> Result<Document, CommandError> {
    let mut min = Document::new();
    let mut max = Document::new();
    let mut fields: Vec<String> = Vec::new();
    for m in measurements {
        for (name, v) in m {
            if layout.meta.as_deref() == Some(name.as_str()) {
                continue;
            }
            if !fields.contains(name) {
                fields.push(name.clone());
            }
            for (acc, want_max) in [(&mut min, false), (&mut max, true)] {
                match acc.get_mut(name) {
                    Some(slot) => {
                        let held = std::mem::replace(slot, Bson::Null);
                        *slot = crate::ts_buckets::fold(Some(held), v, want_max);
                    }
                    None => {
                        acc.insert(name.clone(), crate::ts_buckets::fold(None, v, want_max));
                    }
                }
            }
        }
    }
    if let Some(slot) = min.get_mut(&layout.time) {
        *slot = min_time.clone();
    }
    let mut data = Document::new();
    for field in &fields {
        let mut builder = secantus_core::bsoncolumn::ColumnBuilder::new();
        for m in measurements {
            match m.get(field) {
                Some(v) => {
                    let bytes = encode(&doc! {"": v.clone()})?;
                    builder.append(Some(secantus_core::bsoncolumn::Element {
                        ty: bytes[4],
                        value: &bytes[6..bytes.len() - 1],
                    }));
                }
                None => builder.skip(),
            }
        }
        data.insert(
            field.clone(),
            Bson::Binary(bson::Binary {
                subtype: BinarySubtype::Column,
                bytes: builder.finalize(),
            }),
        );
    }
    let mut doc = doc! {
        "_id": id,
        "control": {
            "version": crate::bucket_catalog::SORTED_VERSION,
            "min": min,
            "max": max,
            "count": measurements.len() as i32,
        },
    };
    if let Some(meta) = meta {
        doc.insert("meta", meta.clone());
    }
    doc.insert("data", data);
    Ok(doc)
}

/// Delete the measurements of `db.coll` that `filter` matches, at most one
/// when `just_one`: each bucket that holds one is rewritten with what is
/// left, or deleted when nothing is (mongod 8.2.11's time-series delete).
/// The measurements deleted, in scan order.
pub(crate) fn delete(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    just_one: bool,
    vars: &Vars,
    collation: Option<&Collation>,
) -> Result<Vec<Document>, CommandError> {
    let Some(layout) = layout_of(storage, db, coll) else {
        return Ok(Vec::new());
    };
    let ns = buckets_ns(coll);
    let bucket_filter = crate::timeseries::bucket_filter(
        filter,
        &layout.time,
        layout.meta.as_deref(),
        layout.span_ms / 1000,
        extended_range(storage, db, coll)?,
    )?;
    let uuid = storage.collection_uuid(db, &ns).ok();
    let mut deleted = Vec::new();
    for bucket in stored_buckets(storage, db, coll)? {
        if just_one && !deleted.is_empty() {
            break;
        }
        if !bucket_filter.is_empty() && !crate::ts_buckets::bucket_matches(&bucket, &bucket_filter)?
        {
            continue;
        }
        let Some(Bson::ObjectId(id)) = bucket.get("_id").cloned() else {
            continue;
        };
        let mut kept = Vec::new();
        let mut gone = Vec::new();
        for m in unpack(&bucket, &layout, (db, coll))? {
            let m = m?;
            let hit = (!just_one || gone.is_empty())
                && (filter.is_empty()
                    || secantus_core::query::matches(&m, filter, vars, collation)
                        .map_err(match_error)?);
            if hit {
                gone.push(m);
            } else {
                kept.push(m);
            }
        }
        if gone.is_empty() {
            continue;
        }
        if let (Some(catalog), Some(uuid)) = (storage.bucket_catalog(), &uuid) {
            catalog.clear_bucket(uuid, &id);
        }
        if kept.is_empty() {
            storage
                .delete_matching(db, &ns, &doc! { "_id": id }, 1)
                .map_err(crate::util::command_error)?;
        } else {
            kept.sort_by_key(|m| layout.time_of(m));
            let min_time = bucket
                .get_document("control")
                .ok()
                .and_then(|c| c.get_document("min").ok())
                .and_then(|m| m.get(&layout.time))
                .cloned()
                .unwrap_or(Bson::Null);
            let doc = rewritten_bucket(id, bucket.get("meta"), &kept, &layout, &min_time)?;
            storage
                .update_matching(db, &ns, &doc! { "_id": id }, &doc, false, false)
                .map_err(crate::util::command_error)?;
        }
        deleted.extend(gone);
    }
    Ok(deleted)
}

/// Create the bucket collection of every time-series collection that has
/// none, as the store is opened, before the server answers anyone.
///
/// A time-series collection is created as two commits, the collection
/// (mongod's view) and then its bucket collection, so a process killed
/// between them leaves a collection with no buckets. An insert makes the
/// missing bucket collection itself and a read of one that is missing
/// finds nothing, but `listCollections` and the bucket namespace would
/// disagree with mongod until then. The number of bucket collections made.
pub fn create_missing_buckets(storage: &dyn Storage) -> Result<usize, CommandError> {
    let _quiet = storage.unreplicated();
    let mut created = 0;
    for db in storage
        .list_databases()
        .map_err(crate::util::command_error)?
    {
        for coll in storage
            .list_collections(&db)
            .map_err(crate::util::command_error)?
        {
            if layout_of(storage, &db, &coll).is_none() {
                continue;
            }
            if !storage
                .collection_exists(&db, &buckets_ns(&coll))
                .map_err(crate::util::command_error)?
            {
                create_buckets(storage, &db, &coll)?;
                created += 1;
            }
            sync_bucket_indexes(storage, &db, &coll)?;
            storage
                .finish_time_series_create(&db, &coll)
                .map_err(crate::util::command_error)?;
        }
    }
    Ok(created)
}

/// A partial filter whose bucket form this server's planner can test a
/// read against: comparisons (`$eq`, `$gt`, `$gte`, `$lt`, `$lte`, or a bare
/// equality) of fields with a scalar, as top-level fields or in `$and`.
fn plain_partial(filter: &Document) -> bool {
    !filter.is_empty()
        && filter.iter().all(|(k, v)| match (k.as_str(), v) {
            ("$and", Bson::Array(items)) => items
                .iter()
                .all(|i| i.as_document().is_some_and(plain_partial)),
            (k, _) if k.starts_with('$') => false,
            (_, Bson::Document(ops)) if ops.keys().next().is_some_and(|o| o.starts_with('$')) => {
                ops.iter().all(|(op, arg)| match op.as_str() {
                    "$eq" | "$gt" | "$gte" | "$lt" | "$lte" => scalar(arg),
                    "$exists" => crate::util::truthy(arg),
                    _ => false,
                })
            }
            (_, arg) => scalar(arg),
        })
}

fn scalar(v: &Bson) -> bool {
    !matches!(
        v,
        Bson::Null
            | Bson::Undefined
            | Bson::Array(_)
            | Bson::Document(_)
            | Bson::RegularExpression(_)
            | Bson::MinKey
            | Bson::MaxKey
    )
}

/// Whether collection index `ix` of a time-series collection is built over
/// its buckets as well: an ascending or descending key on measurement
/// and meta fields (a `hashed` one too, which only the meta field takes,
/// `timeseries.rs`: mongod keeps it on the buckets as `meta`, so a bucket
/// whose meta is an array is refused with 16766, RM-769), with no expiry (a collation is kept), and a partial filter only
/// of the comparisons [`plain_partial`] reads (the ones the planner of this
/// server reads over the buckets, RM-701).
pub(crate) fn built_on_buckets(ix: &Document) -> bool {
    ix.get_str("name").is_ok_and(|n| n != "_id_")
        && ix.get_document("key").is_ok_and(|k| {
            !k.is_empty()
                && k.values().all(|d| {
                    matches!(crate::util::as_i64(d), Some(1 | -1))
                        || secantus_core::hashed::is_hashed_spec(d)
                })
        })
        && !ix.contains_key("expireAfterSeconds")
        && match ix.get("partialFilterExpression") {
            None => true,
            Some(Bson::Document(filter)) => plain_partial(filter),
            Some(_) => false,
        }
}

/// Make the indexes over the buckets of time-series collection `db.coll`
/// the ones mongod keeps there: each index of the collection that
/// [`built_on_buckets`] has its copy, keyed as mongod keys it on the buckets
/// (`{control.min.v: 1, control.max.v: 1}`), and a copy whose index is gone
/// is dropped (mongod keeps the one index, on the buckets). `hidden` follows.
/// Idempotent; run after every command that changes the indexes.
pub(crate) fn sync_bucket_indexes(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<(), CommandError> {
    let Some(layout) = layout_of(storage, db, coll) else {
        return Ok(());
    };
    let ns = buckets_ns(coll);
    if !storage
        .collection_exists(db, &ns)
        .map_err(crate::util::command_error)?
    {
        return Ok(());
    }
    let command_error = crate::util::command_error;
    let on_collection = storage.list_indexes(db, coll).map_err(command_error)?;
    let on_buckets = storage.list_indexes(db, &ns).map_err(command_error)?;
    for ix in on_buckets.iter() {
        let Ok(name) = ix.get_str("name") else {
            continue;
        };
        if name != "_id_"
            && !on_collection
                .iter()
                .any(|c| c.get_str("name") == Ok(name) && built_on_buckets(c))
        {
            storage.drop_index(db, &ns, name).map_err(command_error)?;
        }
    }
    for ix in on_collection.iter().filter(|ix| built_on_buckets(ix)) {
        let (Ok(name), Ok(key)) = (ix.get_str("name"), ix.get_document("key")) else {
            continue;
        };
        let hidden = ix.get_bool("hidden").unwrap_or(false);
        let held = on_buckets.iter().find(|b| b.get_str("name") == Ok(name));
        match held {
            Some(copy) => {
                if copy.get_bool("hidden").unwrap_or(false) != hidden {
                    storage
                        .set_index_options(db, &ns, name, &doc! { "hidden": hidden })
                        .map_err(command_error)?;
                }
            }
            None => {
                let on_buckets_key = crate::ts_buckets::bucket_key(key, &layout);
                let mut spec = doc! { "key": on_buckets_key.clone(), "name": name };
                // A partial index's filter over the buckets, as mongod
                // keeps it there (`timeseries::index_bucket_filter`).
                if let Ok(filter) = ix.get_document("partialFilterExpression") {
                    let over_buckets = crate::timeseries::index_bucket_filter(
                        filter,
                        &layout.time,
                        layout.meta.as_deref(),
                        layout.span_ms,
                    )?;
                    if over_buckets.is_empty() {
                        continue;
                    }
                    spec.insert("partialFilterExpression", over_buckets);
                }
                // A collated index keeps its collation over the buckets
                // (measured 8.2.11: `collation` beside the key).
                if let Some(collation) = ix.get("collation") {
                    spec.insert("collation", collation.clone());
                }
                if hidden {
                    spec.insert("hidden", true);
                }
                storage
                    .create_index(db, &ns, name, &on_buckets_key, &spec)
                    .map_err(command_error)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_indexes_are_built_over_the_buckets() {
        assert!(built_on_buckets(&doc! { "name": "v_1", "key": { "v": 1 } }));
        assert!(built_on_buckets(
            &doc! { "name": "m_1_v_-1", "key": { "m": 1, "v": -1 } }
        ));
        assert!(built_on_buckets(
            &doc! { "name": "p", "key": { "v": 1 }, "partialFilterExpression": { "v": { "$gt": 1 } } }
        ));
        assert!(built_on_buckets(
            &doc! { "name": "p", "key": { "v": 1 }, "partialFilterExpression": { "v": { "$exists": true } } }
        ));
        assert!(built_on_buckets(
            &doc! { "name": "c", "key": { "s": 1 }, "collation": { "locale": "en" } }
        ));
        assert!(built_on_buckets(
            &doc! { "name": "mh", "key": { "m": "hashed" } }
        ));
        for spec in [
            doc! { "name": "_id_", "key": { "_id": 1 } },
            doc! { "name": "p", "key": { "v": 1 }, "partialFilterExpression": { "v": { "$type": "int" } } },
            doc! { "name": "p", "key": { "v": 1 }, "partialFilterExpression": { "v": { "$exists": false } } },
            doc! { "name": "ttl", "key": { "t": 1 }, "expireAfterSeconds": 10 },
            doc! { "name": "g", "key": { "loc": "2dsphere" } },
        ] {
            assert!(!built_on_buckets(&spec), "{spec}");
        }
    }
}
