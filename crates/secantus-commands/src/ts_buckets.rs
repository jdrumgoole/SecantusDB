//! What a time-series collection's buckets are made of, and how a filter
//! and an index key read on them.
//!
//! `mongod` stores a time-series collection as bucket documents in
//! `system.buckets.<name>` and presents the collection as a view that unpacks
//! them; so does this server (`ts_store`, `bucket_catalog`). This module
//! holds the pieces both sides of that use: the collection's layout (its
//! time and meta fields, its bucket span and rounding), the schema a bucket
//! keeps (`Schema`), the running minimum and maximum (`fold`), the
//! bucket-level filter's comparisons (`bucket_matches`), the streaming
//! bucket scan (`BucketScan`), `system.views`' definitions, the bucket
//! validator, and the translation of index keys between the collection and
//! its buckets. Shapes were read from `mongod` 8.2.11.

use std::collections::HashMap;

use std::cmp::Ordering;

use bson::spec::BinarySubtype;
use bson::{Binary, Bson, Document};

use crate::storage::{IndexEntry, IndexFrom, RecordId};
use crate::CommandError;

/// The storage namespace of a time-series collection's buckets.
pub const BUCKETS_PREFIX: &str = "system.buckets.";

/// The stage a read of `system.buckets.<name>` runs: it takes the collection's
/// name and yields its bucket documents. Not a stage a client can name.
pub const BUCKETS_STAGE: &str = "$_secantusBuckets";

/// How a collection's measurements fall into buckets.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Layout {
    pub time: String,
    pub meta: Option<String>,
    pub span_ms: i64,
    pub rounding_ms: i64,
}

impl Layout {
    /// From a collection's stored options; `None` for any other collection.
    pub(crate) fn of(options: &Document) -> Option<Layout> {
        let ts = options.get_document("timeseries").ok()?;
        let whole = |field: &str| ts.get(field).and_then(crate::util::as_i64);
        let granularity = ts.get_str("granularity").unwrap_or("seconds");
        let (span, rounding) = match granularity {
            "minutes" => (86400, 3600),
            "hours" => (2592000, 86400),
            _ => (3600, 60),
        };
        let span = whole("bucketMaxSpanSeconds").unwrap_or(span).max(1);
        // A custom span is stored with its rounding; a granularity implies one.
        let rounding = whole("bucketRoundingSeconds")
            .unwrap_or(if ts.contains_key("granularity") {
                rounding
            } else {
                span
            })
            .max(1);
        Some(Layout {
            time: ts.get_str("timeField").ok()?.to_string(),
            meta: ts.get_str("metaField").ok().map(str::to_string),
            span_ms: span.saturating_mul(1000),
            rounding_ms: rounding.saturating_mul(1000),
        })
    }

    pub(crate) fn time_of(&self, doc: &Document) -> i64 {
        match doc.get(&self.time) {
            Some(Bson::DateTime(t)) => t.timestamp_millis(),
            _ => 0,
        }
    }

    pub(crate) fn meta_of(&self, doc: &Document) -> Option<Bson> {
        let field = self.meta.as_ref()?;
        doc.get(field).map(sorted_keys)
    }
}

/// What a bucket's measurements have held at each path, as `mongod`'s
/// bucket catalog tracks it (`timeseries::bucket_catalog::Schema`, 8.2): a
/// scalar by its canonical type (every number is one type, so is every
/// string), a document by its fields, an array by position. A measurement
/// that holds another kind at a path the bucket has seen -- an int where a
/// string was, a scalar where a document was -- closes the bucket for good
/// (`RolloverReason::kSchemaChange`, a hard close). The meta field is left
/// out; a path a measurement leaves out changes nothing.

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum Schema {
    #[default]
    Unset,
    Value(i32),
    Object(HashMap<String, Schema>),
    Array(Vec<Schema>),
}

/// `canonicalizeBSONType`: the types `mongod` orders as one.
pub(crate) fn canonical_type(v: &Bson) -> i32 {
    match v {
        Bson::MinKey => -1,
        Bson::Undefined => 0,
        Bson::Null => 5,
        Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Decimal128(_) => 10,
        Bson::String(_) | Bson::Symbol(_) => 15,
        Bson::Document(_) => 20,
        Bson::Array(_) => 25,
        Bson::Binary(_) => 30,
        Bson::ObjectId(_) => 35,
        Bson::Boolean(_) => 40,
        Bson::DateTime(_) => 45,
        Bson::Timestamp(_) => 47,
        Bson::RegularExpression(_) => 50,
        Bson::DbPointer(_) => 55,
        Bson::JavaScriptCode(_) => 60,
        Bson::JavaScriptCodeWithScope(_) => 65,
        Bson::MaxKey => 127,
    }
}

impl Schema {
    /// Take `v` in; `false` when its kind conflicts with what is held (the
    /// schema is then part-updated: the caller restores it).
    fn update(&mut self, v: &Bson) -> bool {
        match v {
            Bson::Document(d) => {
                if matches!(self, Schema::Unset) {
                    *self = Schema::Object(HashMap::new());
                }
                let Schema::Object(fields) = self else {
                    return false;
                };
                d.iter().all(|(k, v)| Self::field(fields, k).update(v))
            }
            Bson::Array(a) => {
                if matches!(self, Schema::Unset) {
                    *self = Schema::Array(Vec::new());
                }
                let Schema::Array(items) = self else {
                    return false;
                };
                a.iter().enumerate().all(|(i, v)| {
                    if items.len() <= i {
                        items.push(Schema::Unset);
                    }
                    items[i].update(v)
                })
            }
            scalar => {
                let t = canonical_type(scalar);
                match self {
                    Schema::Unset => {
                        *self = Schema::Value(t);
                        true
                    }
                    Schema::Value(held) => *held == t,
                    _ => false,
                }
            }
        }
    }

    /// (By name, so that a document of many fields costs in step with them:
    /// issue #3117.)
    fn field<'a>(fields: &'a mut HashMap<String, Schema>, name: &str) -> &'a mut Schema {
        if !fields.contains_key(name) {
            fields.insert(name.to_string(), Schema::Unset);
        }
        fields.get_mut(name).expect("just put there")
    }

    /// Take a document in whole: `Schema::parseFromBSON` takes a bucket's
    /// `control.min` and `control.max` this way.
    pub(crate) fn take_all(&mut self, doc: &Document) -> bool {
        if matches!(self, Schema::Unset) {
            *self = Schema::Object(HashMap::new());
        }
        let Schema::Object(fields) = self else {
            return false;
        };
        doc.iter().all(|(k, v)| Self::field(fields, k).update(v))
    }

    /// Take a measurement in, its meta field left out.
    pub(crate) fn take(&mut self, doc: &Document, layout: &Layout) -> bool {
        if matches!(self, Schema::Unset) {
            *self = Schema::Object(HashMap::new());
        }
        let Schema::Object(fields) = self else {
            return false;
        };
        doc.iter()
            .filter(|(k, _)| layout.meta.as_deref() != Some(k.as_str()))
            .all(|(k, v)| Self::field(fields, k).update(v))
    }
}

/// The collection `coll` names when it is the bucket namespace of a
/// time-series collection: `(name, options)`.
pub(crate) fn bucketed(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
) -> Option<(String, Document)> {
    let name = coll.strip_prefix(BUCKETS_PREFIX)?;
    let options = storage.get_collection_options(db, name).ok()?;
    options
        .contains_key("timeseries")
        .then(|| (name.to_string(), options))
}

/// The bucket documents of the time-series collection `db.coll`, as they
/// are stored, in `_id` order.
pub(crate) fn of_collection(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
) -> Result<Vec<Document>, CommandError> {
    crate::ts_store::stored_buckets(storage, db, coll)
}

/// What a read of `db.coll` returns: `found` as read. A time-series
/// collection's reads (`ts_store::find`) already give its measurements in
/// `mongod`'s scan order, each in `mongod`'s field order.
pub(crate) fn as_read(
    _storage: &dyn crate::storage::Storage,
    _db: &str,
    _coll: &str,
    found: Vec<Vec<u8>>,
    _sorted: bool,
) -> Result<Vec<Vec<u8>>, CommandError> {
    Ok(found)
}

/// A read of a time-series collection bucket by bucket, as `mongod`'s
/// cursor stage reads `system.buckets.<name>` under `$_internalUnpackBucket`
/// (measured 8.2.11, 2026-11-09): it buffers bucket documents, those the
/// bucket-level filter passes, and the stage after it unpacks each into its
/// measurements as the cursor reaches it. A refill reads the buckets as
/// they are then and goes on after the last bucket buffered, in `_id`
/// order, which is the order `system.buckets` holds them in.
pub(crate) struct BucketScan {
    db: String,
    coll: String,
    layout: Layout,
    /// The bucket-level filter (`timeseries::bucket_filter`).
    filter: Document,
    /// The buckets are read in descending `_id` order, as `{$natural: -1}`
    /// asks (each still unpacked first measurement first, RM-918).
    backward: bool,
    /// The `_id` of the last bucket buffered.
    after: Option<[u8; 12]>,
    /// The index scans over the buckets the scan reads in the order of: one
    /// for an IXSCAN, the children of an `OR` in turn for a union (RM-701).
    indexes: Vec<IndexPosition>,
    /// The scan [`Self::indexes`] is reading.
    at: usize,
    /// The buckets it has met (a multikey index holds a bucket more than
    /// once, and an `OR` returns a bucket once from its children).
    seen: std::collections::HashSet<RecordId>,
    /// The buckets a trial between several plans handed over before the
    /// first read: the cursor stage's first buffer holds them all (RM-810).
    trial: usize,
    /// Several plans ran a trial for this read.
    contested: bool,
    /// The buckets passing the filter that earlier buffers took.
    taken: usize,
    /// mongod runs this read in its slot-based engine.
    sbe: bool,
    /// The buckets a `$limit` mongod pushes below the unpacking lets pass.
    limit: Option<usize>,
    /// The filters of the `$match`es mongod's slot-based engine runs over
    /// the unpacked buckets, when its cursor stage buffers the rows they
    /// pass (32, then 64, 128, ...) rather than a count of buckets
    /// ([`BucketScan::count_rows`]).
    rows: Option<Vec<Document>>,
    /// The rows of the last bucket read that a full buffer left for the
    /// next (the block-to-row stage hands a block over a row at a time).
    pending: Vec<Vec<u8>>,
    /// The measurements still to come of a bucket too large to unpack into
    /// one buffer.
    rest: Option<crate::ts_store::Unpacked>,
    /// The bucket `rest` is of: its `control.min` time and its fields, as
    /// [`Buffered::mins`] and [`Buffered::fields`] give them.
    rest_of: (i64, usize),
    /// The fields the pipeline keeps of a measurement; `None`: all of them.
    kept: Option<std::collections::BTreeSet<String>>,
    /// The rows earlier buffers took.
    rows_taken: usize,
}

/// The buckets the next buffer takes when `taken` are read and a trial left
/// `trial` buffered ([`BucketScan::refill_size`]).
fn refill(taken: usize, trial: usize) -> usize {
    let (mut reach, mut step) = (32, 32);
    while reach <= taken {
        step *= 2;
        reach += step;
    }
    let want = reach - taken;
    if taken == 0 {
        want.max(trial)
    } else {
        want
    }
}

/// The bounds on the bucket `_id` a bucket-level filter's top-level
/// predicates give (`timeseries::bucket_filter`): where mongod's
/// `CLUSTERED_IXSCAN` of the buckets starts and ends (measured 8.2.11,
/// 2026-12-05: 3 of 5 buckets examined for `t < base + 4h` over a bucket
/// every two hours, 2 under `{$natural: -1}`, 4 for `t > base + 4h`).
#[derive(Default)]
struct IdBounds {
    /// The lowest `_id`, and whether it is included.
    lo: Option<([u8; 12], bool)>,
    hi: Option<([u8; 12], bool)>,
}

impl IdBounds {
    fn of(filter: &Document) -> IdBounds {
        let mut out = IdBounds::default();
        let clauses: Vec<&Document> = match filter.get("$and") {
            Some(Bson::Array(items)) if filter.len() == 1 => {
                items.iter().filter_map(Bson::as_document).collect()
            }
            _ => vec![filter],
        };
        for clause in clauses {
            let Some(Bson::Document(ops)) = clause.get("_id") else {
                continue;
            };
            for (op, v) in ops {
                let Bson::ObjectId(id) = v else { continue };
                let key = id.bytes();
                match op.as_str() {
                    "$gt" | "$gte" => {
                        let incl = op == "$gte";
                        if out.lo.is_none_or(|(k, i)| (key, !incl) > (k, !i)) {
                            out.lo = Some((key, incl));
                        }
                    }
                    "$lt" | "$lte" => {
                        let incl = op == "$lte";
                        if out.hi.is_none_or(|(k, i)| (key, incl) < (k, i)) {
                            out.hi = Some((key, incl));
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    fn below(&self, key: &[u8; 12]) -> bool {
        self.lo
            .is_some_and(|(lo, incl)| key < &lo || (!incl && key == &lo))
    }

    fn above(&self, key: &[u8; 12]) -> bool {
        self.hi
            .is_some_and(|(hi, incl)| key > &hi || (!incl && key == &hi))
    }

    /// `key` lies before where a scan in this direction starts.
    fn before_start(&self, key: &[u8; 12], backward: bool) -> bool {
        if backward {
            self.above(key)
        } else {
            self.below(key)
        }
    }

    /// `key` lies past where a scan in this direction ends.
    fn past_end(&self, key: &[u8; 12], backward: bool) -> bool {
        if backward {
            self.below(key)
        } else {
            self.above(key)
        }
    }
}

/// One index scan of a [`BucketScan`], and the last entry it reached.
struct IndexPosition {
    name: String,
    last: Option<(Vec<u8>, RecordId)>,
    /// The scan's bounds: per key field, the intervals an entry's value
    /// lies in; none for a scan of the whole index.
    bounds: Option<Vec<Vec<EncodedInterval>>>,
    /// No key outside the bounds is examined: they are one run of keys, or
    /// (under `seeks`) intervals the slot-based engine seeks on its own.
    contiguous: bool,
    seeks: bool,
    /// What the scan checks on a key before it fetches the bucket.
    key_filter: Option<Document>,
    /// What the scan's stage rechecks on each bucket it fetches.
    filters: Vec<Document>,
    /// The scan has met a key within its bounds since the last one past
    /// them: the next key past them is the one mongod's IXSCAN examines
    /// before it seeks on (or ends).
    entered: bool,
}

impl IndexPosition {
    /// The start of `scan`.
    fn of(scan: &UnionScan) -> IndexPosition {
        IndexPosition {
            name: scan.index.clone(),
            last: None,
            bounds: Some(scan.bounds.clone()),
            contiguous: scan.contiguous,
            seeks: scan.seeks,
            key_filter: scan.key_filter.clone(),
            filters: scan.filters.clone(),
            entered: false,
        }
    }
}

/// An interval of one key field, as the index's sort-key encodings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EncodedInterval {
    pub lo: Vec<u8>,
    pub lo_incl: bool,
    pub hi: Vec<u8>,
    pub hi_incl: bool,
}

/// One child of an `OR` over indexes of the buckets (mongod's plan for an
/// `$or` whose every branch an index answers): the index, its bounds, and
/// what is rechecked on a bucket it returns.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UnionScan {
    pub index: String,
    pub bounds: Vec<Vec<EncodedInterval>>,
    /// The bounds are one run of keys: the scan ends at the run's end and
    /// examines no key past it.
    pub contiguous: bool,
    /// The slot-based engine seeks each interval of the bounds on its own.
    pub seeks: bool,
    /// What the IXSCAN itself checks on a key, before the bucket is fetched.
    pub key_filter: Option<Document>,
    pub filters: Vec<Document>,
}

/// What one refill of a [`BucketScan`] buffered.
pub(crate) struct Buffered {
    /// The buffered buckets' measurements, in scan order.
    pub docs: Vec<Vec<u8>>,
    /// The scan reached the last bucket.
    pub exhausted: bool,
    /// Bucket documents examined.
    pub examined: i64,
    /// Index keys examined, for a read through an index over the buckets.
    pub keys: i64,
    /// The buckets that passed the filter and were unpacked.
    pub buckets: usize,
    /// How many measurements each of those buckets unpacked to, in order.
    pub sizes: Vec<usize>,
    /// Each of those buckets' `control.min` time, in milliseconds.
    pub mins: Vec<i64>,
    /// How many fields those buckets hold beside the meta field, of the ones
    /// the pipeline keeps.
    pub fields: Vec<usize>,
}

impl BucketScan {
    /// A scan of `db.coll`, when it is a time-series collection; `filter`
    /// is the measurement-level query.
    pub(crate) fn of(
        storage: &dyn crate::storage::Storage,
        db: &str,
        coll: &str,
        _ns: &str,
        filter: &Document,
    ) -> Result<Option<BucketScan>, CommandError> {
        let Some(layout) = storage
            .get_collection_options(db, coll)
            .ok()
            .as_ref()
            .and_then(Layout::of)
        else {
            return Ok(None);
        };
        let filter = crate::timeseries::read_bucket_filter(
            filter,
            &layout.time,
            layout.meta.as_deref(),
            layout.span_ms / 1000,
            crate::ts_store::extended_range(storage, db, coll)?,
        )?;
        Ok(Some(BucketScan {
            db: db.to_string(),
            coll: coll.to_string(),
            layout,
            filter,
            backward: false,
            after: None,
            indexes: Vec::new(),
            at: 0,
            seen: Default::default(),
            trial: 0,
            contested: false,
            taken: 0,
            sbe: false,
            limit: None,
            rows: None,
            pending: Vec::new(),
            rest: None,
            rest_of: (0, 0),
            kept: None,
            rows_taken: 0,
        }))
    }

    /// This scan read in the order of index `name` over the buckets, as
    /// mongod's IXSCAN of it under `$_internalUnpackBucket`; `None` when
    /// the buckets hold no such index or the store cannot stream it.
    pub(crate) fn through_index(
        mut self,
        storage: &dyn crate::storage::Storage,
        name: &str,
        bounds: Option<UnionScan>,
    ) -> Result<Option<BucketScan>, crate::storage::StorageError> {
        let ns = crate::ts_store::buckets_ns(&self.coll);
        if !storage
            .list_indexes(&self.db, &ns)?
            .iter()
            .any(|ix| ix.get_str("name") == Ok(name))
        {
            return Ok(None);
        }
        if storage
            .index_entries_from(&self.db, &ns, name, IndexFrom::Edge, None, 0, false)?
            .is_none()
        {
            return Ok(None);
        }
        self.indexes = vec![match bounds {
            Some(scan) => IndexPosition::of(&scan),
            None => IndexPosition {
                name: name.to_string(),
                last: None,
                bounds: None,
                contiguous: true,
                seeks: true,
                key_filter: None,
                filters: Vec::new(),
                entered: false,
            },
        }];
        Ok(Some(self))
    }

    /// This scan read as mongod's `OR` of the index scans `children`, one
    /// after the other, each bucket once (RM-701); `None` when the buckets
    /// hold no such index or the store cannot stream it.
    pub(crate) fn through_union(
        mut self,
        storage: &dyn crate::storage::Storage,
        children: &[UnionScan],
    ) -> Result<Option<BucketScan>, crate::storage::StorageError> {
        let ns = crate::ts_store::buckets_ns(&self.coll);
        let listed = storage.list_indexes(&self.db, &ns)?;
        let mut positions = Vec::with_capacity(children.len());
        for child in children {
            if !listed
                .iter()
                .any(|ix| ix.get_str("name") == Ok(child.index.as_str()))
                || storage
                    .index_entries_from(
                        &self.db,
                        &ns,
                        &child.index,
                        IndexFrom::Edge,
                        None,
                        0,
                        false,
                    )?
                    .is_none()
            {
                return Ok(None);
            }
            positions.push(IndexPosition::of(child));
        }
        self.indexes = positions;
        Ok(Some(self))
    }

    /// The span a bucket covers, in milliseconds.
    pub(crate) fn span_ms(&self) -> i64 {
        self.layout.span_ms
    }

    /// The bucket-level filter the scan applies.
    pub(crate) fn bucket_filter(&self) -> &Document {
        &self.filter
    }

    /// The bucket-level filter names the meta field, which an index over
    /// the buckets can answer.
    pub(crate) fn filters_meta(&self) -> bool {
        fn names_meta(d: &Document) -> bool {
            d.iter().any(|(k, v)| {
                k == "meta"
                    || k.starts_with("meta.")
                    || match v {
                        Bson::Array(items) => {
                            items.iter().filter_map(Bson::as_document).any(names_meta)
                        }
                        _ => false,
                    }
            })
        }
        names_meta(&self.filter)
    }

    /// The pipeline keeps only the fields `kept` of a measurement.
    pub(crate) fn keep(&mut self, kept: Option<std::collections::BTreeSet<String>>) {
        self.kept = kept;
    }

    /// Read the buckets in descending `_id` order.
    pub(crate) fn read_backward(&mut self, backward: bool) {
        self.backward = backward;
    }

    /// mongod runs this read in its slot-based engine, which counts the
    /// keys of a scan its own way.
    pub(crate) fn run_in_sbe(&mut self, sbe: bool) {
        self.sbe = sbe;
    }

    /// Read no more than `limit` buckets: mongod 8.2.11 puts a `$limit` that
    /// nothing but whole buckets reach below `$_internalUnpackBucket` too, a
    /// bucket holding one measurement or more (measured 2026-11-30: 7 of 300
    /// buckets for `{$limit: 7}`, 200 in one buffer for 200).
    pub(crate) fn limit_buckets(&mut self, limit: Option<usize>) {
        self.limit = limit;
    }

    /// The cursor stage over mongod's slot-based plan of these buckets
    /// buffers the rows `filters` (the `$match`es it runs over the unpacked
    /// measurements) pass, 32 first and then twice as many again, and the
    /// plan reads a bucket at a time until it has them (measured 8.2.11,
    /// 2026-12-14: 11 of 300 buckets of 3 measurements for a buffer of 32
    /// rows, 32 for the 96 after the second, whatever the `$limit` above).
    pub(crate) fn count_rows(&mut self, filters: Vec<Document>) {
        self.rows = Some(filters);
    }

    /// The scan has read all the buckets its limit lets pass.
    pub(crate) fn limit_reached(&self) -> bool {
        self.limit.is_some_and(|l| self.taken >= l)
    }

    /// A trial between several plans handed `buckets` over before this scan
    /// read any (RM-810).
    pub(crate) fn buffer_trial(&mut self, buckets: usize) {
        self.trial = buckets;
    }

    /// Several candidate plans ran a trial for this read, whatever the
    /// winner handed over.
    pub(crate) fn contested(&mut self) {
        self.contested = true;
    }

    /// The scan reads the buckets in order by the classic engine, through no
    /// index, with no trial before it.
    pub(crate) fn plain(&self) -> bool {
        self.indexes.is_empty() && !self.sbe && self.trial == 0 && !self.contested
    }

    /// The scan reads the buckets through one index scan in the classic
    /// engine, with no trial before it (a plan of one candidate).
    pub(crate) fn one_index_scan(&self) -> bool {
        self.indexes.len() == 1 && !self.sbe && self.trial == 0 && !self.contested
    }

    /// The index scans the scan reads through.
    pub(crate) fn index_scans(&self) -> usize {
        self.indexes.len()
    }

    /// The scan reads the buckets in order through no index, with no trial
    /// before it, as the slot-based engine's scan stage does (no cursor
    /// stage, and no stage whose calls the checker counts).
    pub(crate) fn plain_in_sbe(&self) -> bool {
        self.indexes.is_empty() && self.sbe && self.trial == 0 && !self.contested
    }

    /// The scan reads the buckets through one index scan in the slot-based
    /// engine, with no trial before it.
    pub(crate) fn one_index_in_sbe(&self) -> bool {
        self.indexes.len() == 1 && self.sbe && self.trial == 0 && !self.contested
    }

    /// How many buckets the cursor stage's next buffer takes: each buffer
    /// reaches the next of 32, 96, 224, ... buckets in all (the sizes 32, 64,
    /// 128, ... that doubling gives, measured 8.2.11, 2026-11-28), and the
    /// first holds a trial's whole buffer where that is more (101 buckets,
    /// then the buffer that reaches 224).
    pub(crate) fn refill_size(&self) -> usize {
        if self.rows.is_some() {
            return refill(self.rows_taken, 0);
        }
        match self.limit {
            // A plan with a limit fills its buffer to it.
            Some(limit) => limit.saturating_sub(self.taken),
            None => refill(self.taken, self.trial),
        }
    }

    /// The next `want` buckets the filter passes, stopping early once they
    /// come to more than `max_bytes`, unpacked.
    pub(crate) fn next_buffer(
        &mut self,
        storage: &dyn crate::storage::Storage,
        want: usize,
        max_bytes: usize,
    ) -> Result<Buffered, CommandError> {
        if !self.indexes.is_empty() {
            return self.next_indexed(storage, want, max_bytes);
        }
        let mut rows = crate::ts_store::stored_bucket_bytes(storage, &self.db, &self.coll)?;
        if self.backward {
            rows.reverse();
        }
        let bounds = IdBounds::of(&self.filter);
        let mut out = Buffered {
            docs: Vec::new(),
            exhausted: true,
            examined: 0,
            keys: 0,
            buckets: 0,
            sizes: Vec::new(),
            mins: Vec::new(),
            fields: Vec::new(),
        };
        let (mut count, mut bytes) = (0usize, 0usize);
        let by_rows = self.rows.is_some();
        if by_rows {
            let take = want.min(self.pending.len());
            out.docs.extend(self.pending.drain(..take));
            if take > 0 {
                out.sizes.push(take);
                out.mins.push(0);
                out.fields.push(0);
            }
            if !self.pending.is_empty() {
                out.exhausted = false;
                self.rows_taken += out.docs.len();
                return Ok(out);
            }
        }
        if self.take_rest(&mut out, max_bytes)? {
            return Ok(self.indexed_buffer(out, 0, want));
        }
        for raw in rows {
            let document = secantus_core::bsondoc::from_bytes(&raw[..])
                .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
            let Some(Bson::ObjectId(id)) = document.get("_id") else {
                continue;
            };
            let key = id.bytes();
            if self.after.is_some_and(|after| {
                if self.backward {
                    key >= after
                } else {
                    key <= after
                }
            }) {
                continue;
            }
            // mongod's clustered scan seeks to the bound it starts at, and
            // its classic engine examines the bucket past the one it ends
            // at before it stops; the slot-based engine stops without
            // counting it (RM-1044).
            if bounds.before_start(&key, self.backward) {
                continue;
            }
            if self.sbe && bounds.past_end(&key, self.backward) {
                break;
            }
            let full = if by_rows {
                out.docs.len() >= want
            } else {
                count >= want
            };
            if full || (count > 0 && bytes > max_bytes) {
                out.exhausted = false;
                break;
            }
            out.examined += 1;
            self.after = Some(key);
            if bounds.past_end(&key, self.backward) {
                break;
            }
            if !self.filter.is_empty() && !bucket_matches(&document, &self.filter)? {
                continue;
            }
            let before = out.docs.len();
            let rows = crate::ts_store::unpack(&document, &self.layout, (&self.db, &self.coll))?;
            self.take_rows(rows, &mut out, max_bytes)?;
            // The slot-based plan skips a bucket none of whose measurements
            // pass.
            if by_rows && out.docs.len() == before {
                continue;
            }
            bytes += raw.len();
            count += 1;
            out.sizes.push(out.docs.len() - before);
            self.rest_of = (self.control_min(&document), self.fields_of(&document));
            out.mins.push(self.rest_of.0);
            out.fields.push(self.rest_of.1);
            if self.rest.is_some() {
                out.exhausted = false;
                break;
            }
        }
        if by_rows && out.docs.len() > want {
            let excess = out.docs.len() - want;
            self.pending = out.docs.split_off(want);
            if let Some(last) = out.sizes.last_mut() {
                *last -= excess;
            }
            out.exhausted = false;
        }
        out.buckets = count;
        self.taken += count;
        self.rows_taken += out.docs.len();
        Ok(out)
    }
}

/// Whether the measurement `m` passes every one of `filters`.
pub(crate) fn row_passes(m: &Document, filters: &[Document]) -> Result<bool, CommandError> {
    for filter in filters {
        let ok = secantus_core::query::matches(m, filter, &secantus_core::vars::Vars::new(), None)
            .map_err(|f| match f {
                secantus_core::fallback::Fallback::Mongo { code, message, .. } => {
                    CommandError::new(code, crate::util::error_code_name(code), message)
                }
                _ => CommandError::new(2, "BadValue", "unsupported match"),
            })?;
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

impl BucketScan {
    /// Add a bucket's measurements to `out`. A bucket that comes to more
    /// than `max_bytes` unpacked, which only one written by hand does by
    /// much, leaves the others in `rest` for the next buffer.
    fn take_rows(
        &mut self,
        mut rows: crate::ts_store::Unpacked,
        out: &mut Buffered,
        max_bytes: usize,
    ) -> Result<(), CommandError> {
        let mut bytes = 0;
        while bytes <= max_bytes {
            let Some(m) = rows.next().transpose()? else {
                return Ok(());
            };
            if let Some(filters) = &self.rows {
                if !row_passes(&m, filters)? {
                    continue;
                }
            }
            let raw = crate::bsondoc::to_vec(&m)
                .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
            bytes += raw.len();
            out.docs.push(raw);
        }
        self.rest = Some(rows);
        Ok(())
    }

    /// Go on with the bucket the last buffer left part-read; whether `out`
    /// is a buffer to give back.
    fn take_rest(&mut self, out: &mut Buffered, max_bytes: usize) -> Result<bool, CommandError> {
        if self.rest.is_some() && out.docs.is_empty() {
            let rows = self.rest.take().expect("checked");
            self.take_rows(rows, out, max_bytes)?;
            if !out.docs.is_empty() {
                out.sizes.push(out.docs.len());
                out.mins.push(self.rest_of.0);
                out.fields.push(self.rest_of.1);
            }
        } else if self.rest.is_none() {
            return Ok(false);
        }
        out.exhausted &= out.docs.is_empty();
        Ok(!out.docs.is_empty())
    }

    /// The bucket's `control.min` time, in milliseconds.
    /// How many fields `bucket` holds beside its meta field, of those the
    /// pipeline keeps.
    fn fields_of(&self, bucket: &Document) -> usize {
        bucket.get_document("data").map_or(0, |data| {
            data.keys()
                .filter(|k| self.kept.as_ref().is_none_or(|kept| kept.contains(*k)))
                .count()
        })
    }

    fn control_min(&self, bucket: &Document) -> i64 {
        bucket
            .get_document("control")
            .and_then(|c| c.get_document("min"))
            .map(|m| self.layout.time_of(m))
            .unwrap_or(0)
    }

    /// [`Self::next_buffer`] through the indexes: the entries of each from
    /// the last one reached, in turn, each bucket fetched as it is now.
    fn next_indexed(
        &mut self,
        storage: &dyn crate::storage::Storage,
        want: usize,
        max_bytes: usize,
    ) -> Result<Buffered, CommandError> {
        let ns = crate::ts_store::buckets_ns(&self.coll);
        let err = |e| crate::util::command_error(e);
        let mut out = Buffered {
            docs: Vec::new(),
            exhausted: false,
            examined: 0,
            keys: 0,
            buckets: 0,
            sizes: Vec::new(),
            mins: Vec::new(),
            fields: Vec::new(),
        };
        let (mut count, mut bytes) = (0usize, 0usize);
        const CHUNK: usize = 64;
        let by_rows = self.rows.is_some();
        if by_rows {
            let take = want.min(self.pending.len());
            out.docs.extend(self.pending.drain(..take));
            if take > 0 {
                out.sizes.push(take);
                out.mins.push(0);
                out.fields.push(0);
            }
            if !self.pending.is_empty() {
                self.rows_taken += out.docs.len();
                return Ok(out);
            }
        }
        if self.take_rest(&mut out, max_bytes)? {
            return Ok(self.indexed_buffer(out, 0, want));
        }
        loop {
            let full = if by_rows {
                out.docs.len() >= want
            } else {
                count >= want
            };
            if full || (count > 0 && bytes > max_bytes) {
                return Ok(self.indexed_buffer(out, count, want));
            }
            let Some(pos) = self.indexes.get(self.at) else {
                out.exhausted = true;
                return Ok(self.indexed_buffer(out, count, want));
            };
            let (from, after) = match &pos.last {
                Some((k, rid)) => (IndexFrom::Resume(k), Some(rid.clone())),
                None => (IndexFrom::Edge, None),
            };
            // A descending sort on the meta field reads the index from its
            // end, within the bounds a filter gives it or none.
            let backward = self.backward && self.indexes.len() == 1;
            let entries = storage
                .index_entries_from(&self.db, &ns, &pos.name, from, after, CHUNK, backward)
                .map_err(err)?
                .unwrap_or_default();
            if entries.is_empty() {
                // This scan is done: an `OR` goes on with the next child.
                self.at += 1;
                continue;
            }
            let mut stopped = false;
            for IndexEntry { raw, resume, rid } in entries {
                let full = if by_rows {
                    out.docs.len() >= want
                } else {
                    count >= want
                };
                if full || (count > 0 && bytes > max_bytes) {
                    stopped = true;
                    break;
                }
                let pos = &mut self.indexes[self.at];
                pos.last = Some((resume, rid.clone()));
                // An entry outside the scan's bounds is not read. mongod
                // seeks over those below an interval, and examines the key
                // past one, unless the bounds are one run of keys, whose end
                // ends the cursor (one key for `m: 1`, four for `m` in
                // `[1, 3]`), or the slot-based engine seeks each interval
                // (two for the same; measured 8.2.11, 2026-11-30, RM-363).
                if pos.bounds.as_ref().is_some_and(|b| !within(&raw, b)) {
                    if pos.entered {
                        if !(pos.contiguous || (self.sbe && pos.seeks)) {
                            out.keys += 1;
                        }
                        pos.entered = false;
                    }
                    continue;
                }
                out.keys += 1;
                pos.entered = true;
                // A scan alone returns a multikey index's bucket once; an
                // `OR` returns a bucket from its children once, after the
                // child's own recheck.
                let single = self.indexes.len() == 1;
                if single && !self.seen.insert(rid.clone()) {
                    continue;
                }
                let Some(Some(raw)) = storage
                    .records_by_id(&self.db, &ns, std::slice::from_ref(&rid))
                    .map_err(err)?
                    .and_then(|mut v| v.pop())
                else {
                    continue;
                };
                let document = secantus_core::bsondoc::from_bytes(&raw[..])
                    .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
                // The scan's own filter reads the key, so a bucket it leaves
                // out is not fetched (only the bucket's own fields are in a
                // key this reads, so the bucket gives the same answer).
                if let Some(f) = &self.indexes[self.at].key_filter {
                    if !bucket_matches(&document, f)? {
                        continue;
                    }
                }
                out.examined += 1;
                let mut passes = self.filter.is_empty() || bucket_matches(&document, &self.filter)?;
                for f in &self.indexes[self.at].filters {
                    passes = passes && bucket_matches(&document, f)?;
                }
                if !passes || (!single && !self.seen.insert(rid)) {
                    continue;
                }
                let before = out.docs.len();
                let rows =
                    crate::ts_store::unpack(&document, &self.layout, (&self.db, &self.coll))?;
                self.take_rows(rows, &mut out, max_bytes)?;
                // The slot-based plan skips a bucket none of whose measurements
                // pass.
                if by_rows && out.docs.len() == before {
                    continue;
                }
                bytes += raw.len();
                count += 1;
                out.sizes.push(out.docs.len() - before);
                self.rest_of = (self.control_min(&document), self.fields_of(&document));
                out.mins.push(self.rest_of.0);
                out.fields.push(self.rest_of.1);
                if self.rest.is_some() {
                    stopped = true;
                    break;
                }
            }
            if stopped {
                return Ok(self.indexed_buffer(out, count, want));
            }
        }
    }

    /// The buffer an indexed read ends with: the rows of the last bucket past
    /// `want` wait for the next one when the buffer is of rows.
    fn indexed_buffer(&mut self, mut out: Buffered, count: usize, want: usize) -> Buffered {
        if self.rows.is_some() && out.docs.len() > want {
            let excess = out.docs.len() - want;
            self.pending = out.docs.split_off(want);
            if let Some(last) = out.sizes.last_mut() {
                *last -= excess;
            }
            out.exhausted = false;
        }
        out.buckets = count;
        self.taken += count;
        self.rows_taken += out.docs.len();
        out
    }
}

/// Whether an index entry (`raw`: its key fields' ascending sort-key
/// encodings joined by the compound separator) lies within `bounds`, the
/// intervals each key field's value must fall in.
fn within(raw: &[u8], bounds: &[Vec<EncodedInterval>]) -> bool {
    let Some(fields) = secantus_core::sortkey::split_directed(raw, &vec![1; bounds.len()]) else {
        // Not a key this reads: leave the entry to the recheck.
        return true;
    };
    fields.iter().zip(bounds).all(|(value, intervals)| {
        let value: &[u8] = value;
        intervals.iter().any(|i| {
            let above = match value.cmp(&i.lo[..]) {
                Ordering::Greater => true,
                Ordering::Equal => i.lo_incl,
                Ordering::Less => false,
            };
            above
                && match value.cmp(&i.hi[..]) {
                    Ordering::Less => true,
                    Ordering::Equal => i.hi_incl,
                    Ordering::Greater => false,
                }
        })
    })
}

/// Whether bucket document `bucket` passes the bucket-level filter. The
/// `$_internalExpr*` comparisons are `mongod`'s: no type bracketing, a
/// missing field below everything, and an array met on the path always
/// matching (`InternalExprComparisonMatchExpression`); the rest is an
/// ordinary query.
pub(crate) fn bucket_matches(bucket: &Document, filter: &Document) -> Result<bool, CommandError> {
    for (key, value) in filter {
        let ok = match (key.as_str(), value) {
            ("$and", Bson::Array(items)) => {
                let mut all = true;
                for item in items.iter().filter_map(Bson::as_document) {
                    if !bucket_matches(bucket, item)? {
                        all = false;
                        break;
                    }
                }
                all
            }
            ("$or", Bson::Array(items)) => {
                let mut any = false;
                for item in items.iter().filter_map(Bson::as_document) {
                    if bucket_matches(bucket, item)? {
                        any = true;
                        break;
                    }
                }
                any
            }
            (path, Bson::Document(ops))
                if ops.keys().any(|op| op.starts_with("$_internalExpr")) =>
            {
                ops.iter().all(|(op, arg)| {
                    secantus_core::query::internal_expr_matches(bucket, path, op, arg)
                })
            }
            _ => {
                let mut one = Document::new();
                one.insert(key.clone(), value.clone());
                secantus_core::query::matches(bucket, &one, &secantus_core::vars::Vars::new(), None)
                    .map_err(|f| match f {
                        secantus_core::fallback::Fallback::Mongo { code, message, .. } => {
                            CommandError::new(code, crate::util::error_code_name(code), message)
                        }
                        _ => CommandError::new(2, "BadValue", "unsupported bucket filter"),
                    })?
            }
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A stable UUID for a namespace that is derived rather than stored, from
/// the identity of what it is derived from.
pub(crate) fn derived_uuid(seed: &[u8], salt: u8) -> Bson {
    let mut bytes = [0u8; 16];
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ u64::from(salt);
    for (i, slot) in bytes.iter_mut().enumerate() {
        for b in seed {
            hash = (hash ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash = (hash ^ i as u64).wrapping_mul(0x0000_0100_0000_01b3);
        *slot = (hash >> 32) as u8;
    }
    // Version 4, variant 1, as every other collection UUID here reads.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Bson::Binary(Binary {
        subtype: BinarySubtype::Uuid,
        bytes: bytes.to_vec(),
    })
}

/// The stage a read of `system.views` runs: it yields the database's view
/// definitions as `mongod` stores them. Not a stage a client can name.
pub const VIEWS_STAGE: &str = "$_secantusViews";

/// The documents of `<db>.system.views`: one per view, and one per
/// time-series collection, which `mongod` keeps as a view over its buckets.
pub(crate) fn view_definitions(
    storage: &dyn crate::storage::Storage,
    db: &str,
) -> Result<Vec<Document>, CommandError> {
    let mut out = Vec::new();
    for name in storage
        .list_collections(db)
        .map_err(crate::util::command_error)?
    {
        let options = storage
            .get_collection_options(db, &name)
            .map_err(crate::util::command_error)?;
        if let Some(entry) = secantus_core::viewdefs::view_definition(db, &name, &options) {
            out.push(entry);
        }
    }
    Ok(out)
}

/// The stage `mongod`'s view of a time-series collection with the options
/// `ts` unpacks its buckets with.
pub(crate) fn unpack_stage(ts: &Document) -> Document {
    secantus_core::viewdefs::unpack_stage(ts)
}

pub(crate) use secantus_core::buckets::{fold, sorted_keys};

/// Turns [`strict_validator`] off, for the schema alone ([`validator`]).
pub(crate) const LAX_VALIDATOR: &str = "timeseriesDisableStrictBucketValidator";

/// Whether the server parameter that does so is set.
pub(crate) fn lax(ctx: &crate::CommandContext) -> bool {
    ctx.server_params
        .as_ref()
        .is_some_and(|p| p.flag(LAX_VALIDATOR, false))
}

/// What a bucket written by hand into `coll` is held to, when that is the
/// buckets of a time-series collection: its own contents, as `mongod` 8.2.12
/// checks them, or with `lax` the bucket schema alone.
pub(crate) fn validator_of(
    storage: &dyn crate::storage::Storage,
    lax: bool,
    db: &str,
    coll: &str,
) -> Option<Document> {
    let (_, options) = bucketed(storage, db, coll)?;
    let layout = Layout::of(&options)?;
    if lax {
        return Some(validator(&layout.time));
    }
    Some(secantus_core::buckets::strict_validator(
        &layout.time,
        layout.rounding_ms,
        layout.span_ms,
        options.get_document("collation").ok(),
    ))
}

/// The validator `mongod` gives `system.buckets.<name>`.
pub(crate) fn validator(time: &str) -> Document {
    secantus_core::viewdefs::buckets_validator(time)
}

/// An index key on the collection as `mongod` keeps it on the buckets: the
/// meta field is `meta`, and a measurement field is the pair of bounds it
/// lies between.
pub(crate) fn bucket_key(key: &Document, layout: &Layout) -> Document {
    let mut out = Document::new();
    for (field, direction) in key {
        if let Some(rest) = meta_path(field, layout) {
            out.insert(format!("meta{rest}"), direction.clone());
            continue;
        }
        let descending = crate::util::as_i64(direction).is_some_and(|d| d < 0);
        let (first, second) = if descending {
            ("max", "min")
        } else {
            ("min", "max")
        };
        out.insert(format!("control.{first}.{field}"), direction.clone());
        out.insert(format!("control.{second}.{field}"), direction.clone());
    }
    out
}

/// `field` relative to the meta field (`""` for the field itself, `.a` for
/// `<meta>.a`), when it is in it.
fn meta_path<'a>(field: &'a str, layout: &Layout) -> Option<&'a str> {
    let meta = layout.meta.as_deref()?;
    let rest = field.strip_prefix(meta)?;
    (rest.is_empty() || rest.starts_with('.')).then_some(rest)
}

/// The collection's own key for an index key given on the buckets, or `None`
/// when it is not one `mongod` can present on the collection.
pub(crate) fn measurement_key(key: &Document, layout: &Layout) -> Option<Document> {
    let mut out = Document::new();
    let mut fields = key.iter().peekable();
    while let Some((field, direction)) = fields.next() {
        if let Some(rest) = field.strip_prefix("meta") {
            if rest.is_empty() || rest.starts_with('.') {
                out.insert(
                    format!("{}{rest}", layout.meta.as_deref()?),
                    direction.clone(),
                );
                continue;
            }
        }
        // A bound pair, `control.min.f` then `control.max.f` (or reversed
        // for a descending key), is the one field `f`.
        let name = field
            .strip_prefix("control.min.")
            .or_else(|| field.strip_prefix("control.max."))?;
        let (pair, _) = fields.next()?;
        let pair_name = pair
            .strip_prefix("control.min.")
            .or_else(|| pair.strip_prefix("control.max."))?;
        if pair_name != name || pair == field {
            return None;
        }
        out.insert(name.to_string(), direction.clone());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn layout() -> Layout {
        Layout::of(&doc! {"timeseries": {"timeField": "t", "metaField": "m",
        "granularity": "seconds", "bucketMaxSpanSeconds": 3600}})
        .unwrap()
    }

    /// An index entry is read by a scan when each key field lies in one of
    /// its intervals (RM-701).
    /// The cursor stage's buffers reach 32, 96, 224 buckets; a trial's
    /// results are the first one whole (RM-810).
    #[test]
    fn the_buffers_reach_the_next_of_32_96_224_buckets() {
        assert_eq!(refill(0, 0), 32);
        assert_eq!(refill(32, 0), 64);
        assert_eq!(refill(96, 0), 128);
        assert_eq!(refill(0, 50), 50);
        assert_eq!(refill(0, 20), 32);
        assert_eq!(refill(101, 0), 123);
    }

    #[test]
    fn an_entry_is_within_the_bounds_of_its_scan() {
        let key = |v: i32, w: i32| {
            let mut raw = secantus_core::sortkey::encode_value(&Bson::Int32(v), None).unwrap();
            raw.extend_from_slice(secantus_core::sortkey::COMPOUND_SEP);
            raw.extend(secantus_core::sortkey::encode_value(&Bson::Int32(w), None).unwrap());
            raw
        };
        let enc = |v: Bson| secantus_core::sortkey::encode_value(&v, None).unwrap();
        let bounds = vec![
            vec![EncodedInterval {
                lo: enc(Bson::MinKey),
                lo_incl: true,
                hi: enc(Bson::Int32(100)),
                hi_incl: false,
            }],
            vec![EncodedInterval {
                lo: enc(Bson::MinKey),
                lo_incl: true,
                hi: enc(Bson::MaxKey),
                hi_incl: true,
            }],
        ];
        assert!(within(&key(5, 3000), &bounds));
        assert!(within(&key(99, 0), &bounds));
        assert!(!within(&key(100, 0), &bounds));
        assert!(!within(&key(4000, 1), &bounds));
    }

    /// The bucket-level filter's `$_internalExpr*` comparisons: across
    /// types by BSON order, a missing field below everything, an array on
    /// the path matching whatever is asked (RM-348).
    #[test]
    fn a_bucket_filter_compares_as_mongod_does() {
        let bucket = doc! {
            "control": {"min": {"v": 3, "s": "a", "a": [1, 9]}, "max": {"v": 7, "s": "z"}},
            "meta": 4,
        };
        let passes = |f: Document| bucket_matches(&bucket, &f).unwrap();
        assert!(passes(doc! {"control.max.v": {"$_internalExprGte": 7}}));
        assert!(!passes(doc! {"control.max.v": {"$_internalExprGt": 7}}));
        assert!(passes(doc! {"control.min.v": {"$_internalExprLte": 3}}));
        // A number sorts below a string, whatever its value.
        assert!(passes(doc! {"control.max.v": {"$_internalExprLt": "0"}}));
        assert!(passes(doc! {"control.min.s": {"$_internalExprGt": 1000}}));
        // Missing: below everything.
        assert!(!passes(doc! {"control.max.w": {"$_internalExprGte": 0}}));
        assert!(passes(doc! {"control.min.w": {"$_internalExprLt": 0}}));
        // An array on the path matches.
        assert!(passes(doc! {"control.min.a": {"$_internalExprGt": 100}}));
        assert!(passes(doc! {"$or": [
            {"control.max.v": {"$_internalExprGt": 100}},
            {"meta": 4},
        ]}));
        assert!(!passes(doc! {"$and": [
            {"control.max.v": {"$_internalExprGte": 0}},
            {"meta": 5},
        ]}));
    }

    #[test]
    fn index_keys_translate_both_ways() {
        let l = layout();
        let on_buckets = bucket_key(&doc! {"m": 1, "t": 1}, &l);
        assert_eq!(
            on_buckets,
            doc! {"meta": 1, "control.min.t": 1, "control.max.t": 1}
        );
        assert_eq!(
            measurement_key(&on_buckets, &l),
            Some(doc! {"m": 1, "t": 1})
        );
        assert_eq!(
            bucket_key(&doc! {"m.x": -1, "v": -1}, &l),
            doc! {"meta.x": -1, "control.max.v": -1, "control.min.v": -1}
        );
        assert_eq!(measurement_key(&doc! {"meta": 1}, &l), Some(doc! {"m": 1}));
        assert_eq!(measurement_key(&doc! {"control.min.v": 1}, &l), None);
        assert_eq!(measurement_key(&doc! {"data.v": 1}, &l), None);
    }
}
