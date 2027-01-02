//! Streaming reads: a `find` cursor that reads on as `getMore` asks.
//!
//! mongod's executor SAVES its position between batches and each `getMore`
//! RESTORES it on a fresh snapshot, fetching every document as it is now:
//! a collection scan resumes after its RecordId, an index scan after its
//! `(key, RecordId)`. So a document inserted ahead of the position appears,
//! one deleted ahead of it does not, and an index key moved behind the cursor
//! is not returned while one moved ahead is returned again (measured 8.2.11,
//! 2026-10-24; RM-080). Its counts are the batch's own, with no lookahead:
//! the scan stops when the batch is full, and finds the end only when a
//! later batch reads to it.
//!
//! This is that executor over this store: the plan `explain` derives, run
//! stage by stage the way mongod's stages run, over the store's real entries
//! and documents, each pulled as the batch needs it. Each batch reads in the
//! call that asks for it, through the store's per-call session -- a
//! transaction's, inside one -- and at its end every stage YIELDS: what it
//! read ahead is dropped and only its position is kept.
//!
//! The stages:
//!
//! - COLLSCAN, either way;
//! - IXSCAN of any plain index, either way: ascending and descending fields
//!   (an index table holds mongod's KeyString, which keeps a descending
//!   field in mongod's order), collated ones (their entries hold the
//!   collation's sort keys, as mongod's do), the `_id` index (every `_id` in
//!   mongod's order), bounds or `min` / `max`. A multikey scan returns each
//!   document once, remembering across batches what it returned, as mongod's
//!   does. It still passes over an entry that is a whole array rather than
//!   an element that is one, which it tells by the document's own keys;
//!   an index holds mongod's keys only since format 9, so a store of this
//!   format has none. A DISTINCT_SCAN is the same scan, one entry a run;
//! - FETCH, which reads each document as it is now, and drops an entry held
//!   over a yield whose document no longer has that key (mongod's
//!   `isIndexKeyConsistent`);
//! - SKIP below a FETCH (keys examined, documents never read);
//! - OR, each child in turn, each document once;
//! - SORT_MERGE, one head held per child (across batches, as mongod holds
//!   them), the least returned first, each document once;
//! - a SORT of index keys below the FETCH: every key read and sorted for the
//!   first batch, each document fetched as a batch reaches it.
//!
//! - GEO_NEAR_2D / GEO_NEAR_2DSPHERE: a `$near`'s ring search, its rings,
//!   queue and increment kept between batches, each ring reading the
//!   collection as it is when the search reaches it, and the queue handing
//!   out the documents it buffered as it buffered them (RM-347).
//!
//! What does not stream reads as before ([`super::order`]): a sort of whole
//! documents (mongod reads it whole for the first batch too), plans that
//! intersect, and a geo read other than a `$near`, or a text read.

use secantus_core::query::Matcher;
use secantus_core::vars::Vars;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use bson::{doc, Bson, Document};
use secantus_core::collation::Collation;
use secantus_core::geoindex::{Candidate, FieldBounds, Measure, Search, Source};
use secantus_core::heap::{Heap, HeapOrder};
use secantus_core::pulled;
use secantus_core::sortkey::{self, COMPOUND_SEP};

use super::exec::{contiguous, outside_of, ranges, reversed_key, Ranges};
use super::node::{num, IxScan, Node, Stats, WorkCounts};
use crate::storage::{IndexEntry, IndexFrom, RecordId, Storage, StorageError};

/// How many index entries or documents one read of the store takes.
const CHUNK: usize = 256;

/// An index scan's first read of the store: it doubles on each read after,
/// up to [`CHUNK`]. mongod reads one key per unit of work and stops at its
/// bounds; reading ahead in whole chunks made a short range read and
/// decode 256 entries to return ten (RM-365).
const FIRST_CHUNK: usize = 16;

/// What a scan's next chunk of documents may come to, by those of the last.
const READ_AT_ONCE: usize = 8 << 20;

/// What one stage did as it ran, counted as mongod's `PlanStage` counts its
/// `CommonStats` (RM-359): a profile entry's `execStats`.
///
/// A stage that hands a work down to its input (a FETCH, a SKIP, an OR, a
/// SORT reading its input) does not count it: its input does, and the
/// stage's works are its inputs' and its own (`own`). Its own are the works
/// that call no input: a scan's every one, a SORT's or a SORT_MERGE's
/// results, and the work that finds the input already at its end.
#[derive(Clone, Copy, Default)]
struct Tally {
    own: i64,
    advanced: i64,
    /// A work of the stage returned EOF (one ends a stage's run).
    eof_work: bool,
    /// Works past that one that found the stage at its end again.
    eof_again: i64,
    /// The work that waited for the oplog's writes in flight.
    need_yield: i64,
    keys: i64,
    docs: i64,
    /// A FETCH's documents its input had already read (`alreadyHasObj`).
    held: i64,
    seeks: i64,
    dups_tested: i64,
    dups_dropped: i64,
    /// The time spent in the stage's calls, on a coarse clock.
    millis: i64,
}

/// Milliseconds on a coarse clock, as cheap to read as mongod's fast clock
/// source, which times each stage's works (`executionTimeMillisEstimate`).
fn coarse_ms() -> i64 {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        #[cfg(target_os = "linux")]
        let clock = libc::CLOCK_MONOTONIC_COARSE;
        #[cfg(target_os = "macos")]
        let clock = libc::CLOCK_MONOTONIC_RAW_APPROX;
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid timespec for the call to fill.
        unsafe { libc::clock_gettime(clock, &mut ts) };
        // `time_t` and `c_long` are i64 on a 64-bit target, narrower on others.
        #[allow(clippy::unnecessary_cast)]
        let ms = ts.tv_sec as i64 * 1000 + ts.tv_nsec as i64 / 1_000_000;
        ms
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as i64
    }
}

/// A filter's failure on a document, as the store reports one
/// (`secantus_storage::query_fault` through the adapter).
pub(crate) fn fault(f: secantus_core::fallback::Fallback) -> StorageError {
    match f.as_mongo() {
        Some((code, errmsg)) => StorageError::WriteError {
            code,
            errmsg: errmsg.to_string(),
            exec: f.is_exec() || (f.folded_verdict() == Some(false) && !f.is_bare()),
        },
        None => StorageError::WriteError {
            code: 2,
            errmsg: "query uses a construct the Rust server does not support".to_string(),
            exec: false,
        },
    }
}

fn undecodable(e: impl std::fmt::Display) -> StorageError {
    StorageError::Internal(format!("undecodable document: {e}"))
}

/// One batch: the documents (unprojected), each one's RecordId and (when
/// asked for) the index key it was returned at, whether the read reached
/// the end, and what it examined to fill this batch.
pub(crate) struct Batch {
    pub docs: Vec<Vec<u8>>,
    pub rids: Vec<RecordId>,
    pub keys: Vec<Option<Document>>,
    /// Per document, the key pattern of the index a covered plan answered
    /// it from: mongod builds that row of the key, in the pattern's order
    /// (RM-569).
    pub covered: Vec<Option<Document>>,
    /// The statement's yields (`deadline::yields`) when each document was
    /// read: a write that holds it past a later yield reads it again.
    pub yields: Vec<i64>,
    pub exhausted: bool,
    pub keys_examined: i64,
    pub docs_examined: i64,
}

/// A read made whole ([`Stream::read_all`]).
#[derive(Default)]
pub(crate) struct ReadAll {
    pub docs: Vec<Vec<u8>>,
    pub rids: Vec<RecordId>,
    pub keys: Vec<Option<Document>>,
    pub keys_examined: i64,
    pub docs_examined: i64,
}

/// What a read beyond the plan asks of the stream.
#[derive(Default)]
pub(crate) struct Options<'a> {
    /// The key each document was returned at (`returnKey`, `{$meta:
    /// "indexKey"}`).
    pub keys: bool,
    /// `min` / `max`: where the hinted scan starts and stops.
    pub min: Option<&'a Document>,
    pub max: Option<&'a Document>,
    /// The command's collation, which a sort of index keys compares under.
    pub collation: Option<&'a Collation>,
    /// A blocking sort's memory budget and whether it may spill to disk
    /// (`allowDiskUse`), held to as mongod's `SORT` holds to it (RM-315).
    pub sort_budget: Option<(secantus_core::memlimit::Budgets, bool)>,
    /// The slot-based engine runs the plan, its blocking sort included, and
    /// these stages after it: the sort's rows hold what they read.
    pub sort_rows_for: Option<&'a [Bson]>,
    /// Keep what a blocking sort of documents takes in, in the order the
    /// plan gives it ([`Stream::take_sort_input`]).
    pub keep_sort_input: bool,
}

/// What a scan knows of its index.
struct IndexMeta {
    name: String,
    /// The key pattern, as the index was created.
    key: Document,
    fields: Vec<String>,
    dirs: Vec<i32>,
    collation: Option<Collation>,
    sparse: bool,
    multikey: bool,
}

/// The index entry a document was found at: the index, and each field's
/// ascending key.
#[derive(Clone)]
struct EntryKey {
    meta: Arc<IndexMeta>,
    parts: Vec<Vec<u8>>,
}

/// A document on its way up the plan (mongod's working set member): its
/// RecordId, the entry that found it, and the document once fetched.
struct Member {
    rid: RecordId,
    doc: Option<Vec<u8>>,
    entry: Option<EntryKey>,
    /// Found before the last yield and not fetched since.
    stale: bool,
    /// Returned by an index scan no FETCH reads for: a covered plan's,
    /// answered from the index key (RM-569).
    from_keys: bool,
}

/// One result, with what a caller may want of it.
/// What one of a plan's results weighs toward a cursor stage's buffer, or
/// `None` where it is not worked out.
pub(crate) type Weigh<'a> = &'a dyn Fn(&[u8]) -> Option<usize>;

struct Found {
    doc: Vec<u8>,
    rid: RecordId,
    entry: Option<EntryKey>,
    /// The statement's yields when the plan returned it.
    yields: i64,
    /// Answered from the index key (`Member::from_keys`).
    from_keys: bool,
}

/// The plan's state between batches.
struct Cx<'a> {
    storage: &'a dyn Storage,
    db: &'a str,
    coll: &'a str,
    vars: &'a Vars,
    keys: i64,
    docs: i64,
    /// How many more results the batch takes (0: as many as its bytes
    /// allow): what a FETCH may read ahead.
    want: usize,
    /// The read is below a write, which may itself have deleted the
    /// document a scan stopped at.
    write: bool,
    /// How a write's read yields ([`Cx::yielded`]).
    pace: Pace,
    /// The indexes the plan of a write's read reads.
    indexes: &'a [String],
    /// The read has found documents its write takes before the next yield,
    /// and it stopped for that.
    holding: bool,
    paused: bool,
}

/// A write's read between its yields (RM-843).
#[derive(Clone)]
struct Pace {
    /// The collection the read began on, and the tables of the indexes it
    /// reads, noted before its first yield: one dropped at a yield ends it.
    began: Option<Vec<u8>>,
    tables: Vec<(String, Option<String>)>,
    /// The most a stage may read ahead of where it stands: a yield drops
    /// what was read ahead, so after one it is no more than the read got
    /// through since the yield before, doubled, and grows again from there.
    ahead: usize,
    /// The works since the last yield.
    works: usize,
}

impl Default for Pace {
    fn default() -> Self {
        Pace {
            began: None,
            tables: Vec::new(),
            ahead: CHUNK,
            works: 0,
        }
    }
}

impl Cx<'_> {
    /// The yield point before a write's plan does its next work, as mongod's
    /// executor asks `shouldYieldOrInterrupt` before each `work()` call,
    /// one that finds no document included. True when the statement
    /// yielded: it let its locks go and took them again, and the caller
    /// drops what it read ahead, to read on at a new snapshot. A collection
    /// or an index of the plan's dropped meanwhile ends the read with 175
    /// (RM-843). A read below no write does not yield here.
    ///
    /// A read holding documents its write has yet to take stops first
    /// ([`Self::paused`]): mongod's update stage writes each before the work
    /// that finds the next.
    fn yielded(&mut self) -> Result<bool, StorageError> {
        if !self.write {
            return Ok(false);
        }
        self.pace.works += 1;
        if !secantus_core::deadline::yield_due() {
            return Ok(false);
        }
        if self.holding {
            self.paused = true;
            return Err(StorageError::Internal("the read paused".into()));
        }
        if self.pace.began.is_none() {
            self.pace.began = self.storage.collection_uuid_now(self.db, self.coll)?;
            for name in self.indexes {
                let table = self.storage.index_ident(self.db, self.coll, name);
                self.pace.tables.push((name.clone(), table));
            }
        }
        if !secantus_core::deadline::yield_point().map_err(|_| out_of_time())? {
            return Ok(false);
        }
        self.storage
            .check_not_dropped(self.db, self.coll, &self.pace.began)?;
        for (name, table) in &self.pace.tables {
            if self.storage.index_ident(self.db, self.coll, name) != *table {
                return Err(StorageError::WriteError {
                    code: 175,
                    errmsg: format!("query plan killed :: index '{name}' dropped"),
                    exec: true,
                });
            }
        }
        self.pace.ahead = (self.pace.works * 2).clamp(1, CHUNK);
        self.pace.works = 0;
        Ok(true)
    }

    /// How many rows a stage that would read `want` ahead reads now.
    fn read_ahead(&mut self, want: usize) -> usize {
        let now = want.min(self.pace.ahead);
        self.pace.ahead = (self.pace.ahead * 2).min(CHUNK);
        now
    }

    /// The document behind `rid` as it is now, `None` when it is gone.
    fn read(&self, rid: RecordId) -> Result<Option<Vec<u8>>, StorageError> {
        let Some(mut found) = self.storage.records_by_id(self.db, self.coll, &[rid])? else {
            return Err(StorageError::Internal("this store cannot stream".into()));
        };
        Ok(found.pop().flatten())
    }

    fn matches(&self, blob: &[u8], filter: &Matcher) -> Result<bool, StorageError> {
        let raw = bson::RawDocument::from_bytes(blob).map_err(undecodable)?;
        filter.matches_raw(raw, self.vars).map_err(fault)
    }
}

/// The key of `meta`'s index that `doc` gives whose every field `agrees`
/// names is the entry's (`parts`, each field's ascending key): mongod's keys
/// (`secantus_core::array_keys`).
fn entry_values(
    meta: &IndexMeta,
    doc: &Document,
    parts: &[Vec<u8>],
    agrees: impl Fn(usize) -> bool,
) -> Option<Vec<Bson>> {
    let paths: Vec<&str> = meta.fields.iter().map(String::as_str).collect();
    secantus_core::index_keys::key_tuples(doc, &paths, meta.sparse)
        .into_iter()
        .find(|tuple| {
            tuple.iter().enumerate().all(|(i, v)| {
                !agrees(i)
                    || parts.get(i).is_some_and(|part| {
                        sortkey::encode_value(v, meta.collation.as_ref()).is_ok_and(|k| k == *part)
                    })
            })
        })
}

/// Whether `entry` is one of mongod's keys for `blob`.
fn holds_entry(entry: &EntryKey, blob: &[u8]) -> Result<bool, StorageError> {
    let doc = secantus_core::bsondoc::from_bytes(blob).map_err(undecodable)?;
    Ok(entry_values(&entry.meta, &doc, &entry.parts, |_| true).is_some())
}

/// An entry read from the index: its stored key, RecordId, each field's
/// ascending key and each field's key in SCAN order.
struct Entry {
    raw: Vec<u8>,
    /// Where a read resumes after this entry.
    resume: Vec<u8>,
    rid: RecordId,
    asc: Vec<Vec<u8>>,
    scan: Vec<Vec<u8>>,
}

/// How a scan is bounded.
enum Limits {
    /// The plan's index bounds, per field, in scan order.
    Ranges {
        ranges: Vec<Ranges>,
        contiguous: bool,
    },
    /// `min` (inclusive) to `max` (exclusive), as stored keys.
    MinMax {
        min: Option<Vec<u8>>,
        max: Option<Vec<u8>>,
    },
}

/// Where an index scan starts: the index's own edge, or the values of the
/// first entries it can need.
enum Start {
    Edge,
    Values(Vec<Bson>),
}

/// Where a seek lands: each leading field's key, and whether a key equal to
/// it there is at the point or before it.
type SeekPoint = Vec<(Vec<u8>, bool)>;

/// An index scan's bounds and position.
struct IndexScan {
    meta: Arc<IndexMeta>,
    /// Last entry first.
    backward: bool,
    limits: Limits,
    /// Where the scan starts.
    start: Start,
    done: bool,
    /// The last entry the scan consumed: where the next read resumes.
    last: Option<(Vec<u8>, RecordId)>,
    /// Entries read ahead of the position, dropped at a yield.
    buf: VecDeque<Entry>,
    /// The store has nothing after `buf`.
    end: bool,
    /// A multikey scan's documents returned so far.
    seen: HashSet<RecordId>,
    /// A DISTINCT_SCAN: the first entry of each run of this many leading
    /// keys, and the last such run returned.
    distinct: Option<usize>,
    run: Option<Vec<Vec<u8>>>,
    /// A seek under way: the entries before this point are passed over, not
    /// examined.
    seek: Option<SeekPoint>,
    /// A COUNT_SCAN: mongod's counts the call that finds its end as a key
    /// examined, whether or not the index holds a key past the bounds
    /// (`CountScan::doWork` counts before it looks; measured 8.2.11: a
    /// count of `{x: {$gt: 3}}` over keys 0 to 11 examines 9).
    count_scan: bool,
    /// Run as SBE's `ixseek` runs it: a key outside the bounds, which a
    /// seek per interval never returns, is not examined (RM-1019, measured
    /// 8.2.11: a `$count` over `b: {$in: [1, 2]}` of `b_-1` examines 13
    /// keys, the 13 inside).
    sbe: bool,
    /// The end has been counted.
    ended: bool,
    /// How many entries the next read of the store takes.
    chunk: usize,
    /// Every RecordId read from the store, when asked for ([`scan_reach`]).
    read: Option<Vec<RecordId>>,
    t: Tally,
}

/// What one unit of an index scan's work did.
enum Step {
    Entry(Member),
    Seek,
    End,
}

/// Where an index scan stood before it produced an entry: what a FETCH
/// that read ahead rewinds it to at a yield, so the next batch reads on from
/// the last entry handed out, as mongod's scan does.
struct Snap {
    last: Option<(Vec<u8>, RecordId)>,
    done: bool,
    run: Option<Vec<Vec<u8>>>,
    seek: Option<SeekPoint>,
    /// The batch's keys examined at that point.
    keys: i64,
    /// The scan's own tally at that point.
    t: Tally,
}

impl IndexScan {
    fn snapshot(&self, keys: i64) -> Snap {
        Snap {
            last: self.last.clone(),
            done: self.done,
            run: self.run.clone(),
            seek: self.seek.clone(),
            keys,
            t: self.t,
        }
    }

    /// Back to `snap`: the entries produced since are read again by the
    /// next batch, and a multikey scan forgets it returned them.
    fn rewind(&mut self, snap: Snap, unread: &[RecordId]) {
        self.last = snap.last;
        self.done = snap.done;
        self.run = snap.run;
        self.seek = snap.seek;
        self.t = snap.t;
        self.buf.clear();
        self.end = false;
        if self.meta.multikey {
            for rid in unread {
                self.seen.remove(rid);
            }
        }
    }

    /// Whether an entry is at the front, reading the next chunk if need be.
    fn fill(&mut self, cx: &Cx) -> Result<bool, StorageError> {
        if self.buf.is_empty() && !self.end {
            self.refill(cx)?;
        }
        Ok(!self.buf.is_empty())
    }

    fn refill(&mut self, cx: &Cx) -> Result<(), StorageError> {
        let (from, after) = match (&self.last, &self.start) {
            (Some((resume, rid)), _) => (IndexFrom::Resume(resume), Some(rid.clone())),
            (None, Start::Edge) => (IndexFrom::Edge, None),
            (None, Start::Values(values)) => (IndexFrom::Values(values), None),
        };
        let Some(rows) = cx.storage.index_entries_from(
            cx.db,
            cx.coll,
            &self.meta.name,
            from,
            after,
            self.chunk,
            self.backward,
        )?
        else {
            return Err(StorageError::Internal(
                "this store cannot stream an index scan".into(),
            ));
        };
        if rows.len() < self.chunk {
            self.end = true;
        }
        self.chunk = (self.chunk * 2).min(CHUNK);
        let unreadable = || {
            StorageError::Internal(format!(
                "index {} holds an entry this server cannot read",
                self.meta.name
            ))
        };
        for IndexEntry { raw, rid, resume } in rows {
            if let Some(read) = self.read.as_mut() {
                read.push(rid.clone());
            }
            let asc: Vec<Vec<u8>> = sortkey::split_directed(&raw, &self.meta.dirs)
                .ok_or_else(unreadable)?
                .into_iter()
                .zip(&self.meta.dirs)
                .map(|(part, dir)| sortkey::ascending_part(part, *dir))
                .collect();
            let scan = asc
                .iter()
                .zip(&self.meta.dirs)
                .map(|(part, dir)| {
                    if (*dir < 0) != self.backward {
                        reversed_key(part)
                    } else {
                        part.clone()
                    }
                })
                .collect();
            self.buf.push_back(Entry {
                raw,
                resume,
                rid,
                asc,
                scan,
            });
        }
        Ok(())
    }

    /// Consume the front entry: the scan's position moves past it.
    fn pop(&mut self) -> Option<Entry> {
        let e = self.buf.pop_front()?;
        self.last = Some((e.resume.clone(), e.rid.clone()));
        Some(e)
    }

    /// Where the front entry stands against the bounds: inside (`None`),
    /// or the first field outside and whether a later interval of it could
    /// still be reached.
    fn outside(&self) -> Option<(usize, bool)> {
        let e = &self.buf[0];
        match &self.limits {
            Limits::Ranges { ranges, .. } => outside_of(ranges, &e.scan),
            Limits::MinMax { min, max } => {
                let (low, high) = if self.backward {
                    (max, min)
                } else {
                    (min, max)
                };
                // Walking up, a key at or past `max` ends the scan; walking
                // down, a key below `min` does. `max` itself is never in.
                let past = if self.backward {
                    high.as_ref().is_some_and(|m| e.raw < *m)
                } else {
                    high.as_ref().is_some_and(|m| e.raw >= *m)
                };
                let before = if self.backward {
                    low.as_ref().is_some_and(|m| e.raw >= *m)
                } else {
                    low.as_ref().is_some_and(|m| e.raw < *m)
                };
                if past {
                    Some((0, false))
                } else if before {
                    Some((0, true))
                } else {
                    None
                }
            }
        }
    }

    /// Whether the front entry is not a key of mongod's: a whole-array key
    /// besides its elements', which an index of this store's format does not
    /// hold (kept as a check, not a repair). Only an array-ranked key in a
    /// multikey index can be one; the document says.
    fn foreign(&self, cx: &Cx) -> Result<bool, StorageError> {
        if !self.meta.multikey {
            return Ok(false);
        }
        let e = &self.buf[0];
        let arrays: Vec<usize> = e
            .asc
            .iter()
            .enumerate()
            .filter(|(_, p)| p.first() == Some(&sortkey::RANK_ARRAY))
            .map(|(i, _)| i)
            .collect();
        if arrays.is_empty() {
            return Ok(false);
        }
        let Some(blob) = cx.read(e.rid.clone())? else {
            return Ok(true);
        };
        let doc = secantus_core::bsondoc::from_bytes(blob.as_slice()).map_err(undecodable)?;
        Ok(entry_values(&self.meta, &doc, &e.asc, |i| arrays.contains(&i)).is_none())
    }

    /// [`super::exec::Scan`]'s work over the store's entries: an entry
    /// inside the bounds, a key that sends the scan seeking (counted; the
    /// keys it seeks past are not), or the end.
    fn work(&mut self, cx: &mut Cx) -> Result<Step, StorageError> {
        loop {
            if self.done {
                return Ok(Step::End);
            }
            if !self.fill(cx)? {
                self.done = true;
                return Ok(Step::End);
            }
            if self.foreign(cx)? {
                self.pop();
                continue;
            }
            // A seek passes over the entries before the point it seeks.
            if let Some(point) = &self.seek {
                if super::exec::before_point(&self.buf[0].scan, point) {
                    self.pop();
                    continue;
                }
                self.seek = None;
            }
            let Some((field, ahead)) = self.outside() else {
                // A DISTINCT_SCAN seeks past the rest of the run it returned.
                if let Some(width) = self.distinct {
                    let front = &self.buf[0].scan;
                    let run = &front[..width.min(front.len())];
                    if self.run.as_deref() == Some(run) {
                        self.pop();
                        continue;
                    }
                    self.run = Some(run.to_vec());
                }
                cx.keys += 1;
                self.t.keys += 1;
                self.t.own += 1;
                let e = self.pop().expect("an entry is at the front");
                // A DISTINCT_SCAN returns each value, whichever document
                // holds it: a document is returned once by any other scan.
                if self.meta.multikey && self.distinct.is_none() {
                    self.t.dups_tested += 1;
                    if !self.seen.insert(e.rid.clone()) {
                        // mongod's scan spends the work and needs more time.
                        self.t.dups_dropped += 1;
                        continue;
                    }
                }
                self.t.advanced += 1;
                return Ok(Step::Entry(Member {
                    rid: e.rid.clone(),
                    doc: None,
                    entry: Some(EntryKey {
                        meta: self.meta.clone(),
                        parts: e.asc,
                    }),
                    stale: false,
                    from_keys: false,
                }));
            };
            let contiguous = match &self.limits {
                Limits::Ranges { contiguous, .. } => *contiguous,
                Limits::MinMax { .. } => true,
            };
            if contiguous {
                // Before the run: not examined. After it: the scan is over.
                if ahead {
                    self.pop();
                    continue;
                }
                // An IXSCAN's cursor stops at the end key, but a
                // DISTINCT_SCAN has none: its last seek lands on the key past
                // the bounds, which it examines before it finds it is done
                // (`DistinctScan::doWork` counts each key a seek returns;
                // measured 8.2.11: `distinct("x", {x: {$lt: 4}})` over keys 0
                // to 11 examines 5). RM-377.
                if self.distinct.is_some() {
                    cx.keys += 1;
                    self.t.keys += 1;
                }
                self.done = true;
                return Ok(Step::End);
            }
            if !self.sbe {
                cx.keys += 1;
                self.t.keys += 1;
            }
            let Limits::Ranges { ranges, .. } = &self.limits else {
                unreachable!("`min` / `max` bound one run of keys");
            };
            let key = &self.buf[0].scan;
            // `IndexBoundsChecker::checkKey`: the scan is over when no
            // earlier field can move on to another key inside the bounds.
            if !ahead && super::exec::on_last_points(ranges, key, field) {
                self.done = true;
                return Ok(Step::End);
            }
            // Seek: to the field's next interval, or past every key with the
            // same prefix. The work that examined the key seeks, and needs
            // more time.
            self.seek = Some(super::exec::next_point(ranges, key, field, ahead));
            self.t.own += 1;
            self.t.seeks += 1;
            self.pop();
            return Ok(Step::Seek);
        }
    }

    fn next(&mut self, cx: &mut Cx) -> Result<Option<Member>, StorageError> {
        // A scan at its end is worked no more (mongod's executor stops).
        if self.t.eof_work {
            return Ok(None);
        }
        let started = coarse_ms();
        // The first work seeks to the start of the bounds.
        if self.t.own == 0 {
            self.t.seeks += 1;
        }
        let out = loop {
            match self.work(cx) {
                Ok(Step::Entry(m)) => break Ok(Some(m)),
                Ok(Step::Seek) => continue,
                Ok(Step::End) => {
                    if self.count_scan && !self.ended {
                        self.ended = true;
                        cx.keys += 1;
                        self.t.keys += 1;
                    }
                    // The work that finds the end.
                    self.t.own += 1;
                    self.t.eof_work = true;
                    break Ok(None);
                }
                Err(e) => break Err(e),
            }
        };
        self.t.millis += coarse_ms() - started;
        out
    }
}

/// A collection scan's position.
struct CollScan {
    /// After this RecordId (before it, backward).
    after: Option<RecordId>,
    backward: bool,
    filter: Option<Matcher>,
    buf: VecDeque<(RecordId, Vec<u8>)>,
    end: bool,
    /// The statement's yields (`deadline::yields`) at the short read that set
    /// `end`: a scan that yielded since reads on once more, as mongod's
    /// resumes at a fresh snapshot, which holds what was inserted meanwhile
    /// (RM-843: an `updateMany` reaches a document inserted during its
    /// yield).
    short_at: Option<i64>,
    /// A clustered collection's scan between two `_id`s (CLUSTERED_IXSCAN):
    /// it starts at the near end's RecordId and stops at the first document
    /// past the far one, which it examines (RM-819).
    range: Option<super::node::RidRange>,
    /// The far end's RecordId and whether it is inside, once the scan has
    /// started.
    far: Option<(Vec<u8>, bool)>,
    /// A scan of the oplog that has not started.
    oplog: Option<super::node::OplogScan>,
    /// The last position a scan of the oplog may return.
    last: Option<i64>,
    /// The scan read past its far end, where nothing can follow it.
    passed: bool,
    /// How many documents the next read of the store takes.
    chunk: usize,
    /// `after` is a document the scan was given, not where it starts.
    seen: bool,
    /// Whether the collection is capped, once it has been looked up.
    capped: std::cell::Cell<Option<bool>>,
    t: Tally,
}

impl CollScan {
    fn new(backward: bool, filter: Option<Document>, end: bool) -> CollScan {
        CollScan {
            after: None,
            backward,
            filter: filter.map(Matcher::from),
            buf: VecDeque::new(),
            end,
            short_at: None,
            range: None,
            far: None,
            oplog: None,
            last: None,
            passed: false,
            chunk: CHUNK,
            seen: false,
            capped: std::cell::Cell::new(None),
            t: Tally::default(),
        }
    }

    /// A scan of the oplog, as it starts: it waits for the writes in
    /// flight, whichever way it reads, and a bounded one is positioned just
    /// before its first entry. Its reads start small, as an index scan's do:
    /// an entry may be as long as a transaction.
    fn start_oplog(&mut self, cx: &Cx) -> Result<(), StorageError> {
        let Some(scan) = self.oplog.take() else {
            return Ok(());
        };
        cx.storage.wait_for_oplog_visibility();
        if scan.waits {
            // The wait is a yield of mongod's: one check for interrupt as it
            // waits, and the yield's own (measured 8.2.11: three checks with
            // the lock's, and `numYields: 1`).
            secantus_core::deadline::check_for_interrupt().map_err(|_| out_of_time())?;
            secantus_core::deadline::yield_now().map_err(|_| out_of_time())?;
            self.t.own += 1;
            self.t.need_yield += 1;
        }
        if let Some(min) = scan.min {
            self.after = Some(RecordId::Long(min - 1));
        }
        self.last = scan.max;
        self.chunk = match cx.want {
            0 => FIRST_CHUNK,
            want => want.min(FIRST_CHUNK),
        };
        Ok(())
    }

    /// Where the scan stopped must still be there for it to go on from in
    /// a capped collection: what was deleted from its front may reach past
    /// it, and the scan would pass over those documents unread. mongod ends
    /// the cursor (measured 8.2.11, 2026-12-01: either way).
    ///
    /// Each read of the store is of its own snapshot, so this is asked
    /// AFTER one, before what it read is used: a document that is still
    /// there then was there when the read was made, and so was everything
    /// after it. Asked only before, it would miss what was deleted between
    /// the two.
    fn check_position(
        &self,
        storage: &dyn Storage,
        db: &str,
        coll: &str,
    ) -> Result<(), StorageError> {
        let Some(after) = self
            .after
            .as_ref()
            .filter(|_| self.seen && !self.t.eof_work)
        else {
            return Ok(());
        };
        let capped = match self.capped.get() {
            Some(capped) => capped,
            None => {
                let capped = storage.collection_is_capped(db, coll)?;
                self.capped.set(Some(capped));
                capped
            }
        };
        if !capped {
            return Ok(());
        }
        let held = storage.records_by_id(db, coll, std::slice::from_ref(after))?;
        if !matches!(held.as_deref(), Some([None])) {
            return Ok(());
        }
        let at = after.as_long().unwrap_or_default();
        Err(StorageError::WriteError {
            code: 136,
            errmsg: format!(
                "CollectionScan died due to position in capped collection being deleted. \
                 Last seen record id: RecordId({at})"
            ),
            exec: false,
        })
    }

    /// Position a ranged scan on its near end, buffering the document at
    /// that end when it is inside, and note where it stops. `false`: the
    /// store keys this collection by no `_id`, so it cannot run the range.
    fn start(&mut self, cx: &mut Cx) -> Result<bool, StorageError> {
        let Some(range) = self.range.take() else {
            return Ok(true);
        };
        let (near, near_incl, far, far_incl) = if self.backward {
            (&range.max, range.max_incl, &range.min, range.min_incl)
        } else {
            (&range.min, range.min_incl, &range.max, range.max_incl)
        };
        let key = |id: &Bson| -> Result<Option<Vec<u8>>, StorageError> {
            Ok(match cx.storage.cluster_key(cx.db, cx.coll, id)? {
                Some(RecordId::Bytes(b)) => Some(b),
                _ => None,
            })
        };
        let (Some(near_key), Some(far_key)) = (key(near)?, key(far)?) else {
            return Ok(false);
        };
        if near_incl {
            let rid = RecordId::Bytes(near_key.clone());
            if let Some(blob) = cx.read(rid.clone())? {
                self.buf.push_back((rid, blob));
            }
        }
        self.after = Some(RecordId::Bytes(near_key));
        self.far = Some((far_key, far_incl));
        Ok(true)
    }

    /// The scan yielded: it reads on from its position at a new snapshot.
    fn drop_read_ahead(&mut self) {
        self.buf.clear();
        self.end = false;
        self.short_at = None;
    }

    /// Whether the document at `rid` is past the far end of a ranged scan.
    fn past(&self, rid: &RecordId) -> bool {
        if let (Some(last), RecordId::Long(at)) = (self.last, rid) {
            return *at > last;
        }
        let (Some((far, incl)), RecordId::Bytes(at)) = (&self.far, rid) else {
            return false;
        };
        let o = at.as_slice().cmp(far.as_slice());
        let beyond = if self.backward {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        };
        o == beyond || (!incl && o == std::cmp::Ordering::Equal)
    }

    /// Each document is a work, advanced when it matches; the end is one
    /// more.
    fn next(&mut self, cx: &mut Cx) -> Result<Option<Member>, StorageError> {
        if self.t.eof_work {
            return Ok(None);
        }
        let started = coarse_ms();
        let out = self.scan(cx);
        match &out {
            Ok(Some(_)) => self.t.advanced += 1,
            Ok(None) => {
                self.t.own += 1;
                self.t.eof_work = true;
            }
            Err(_) => {}
        }
        self.t.millis += coarse_ms() - started;
        out
    }

    fn scan(&mut self, cx: &mut Cx) -> Result<Option<Member>, StorageError> {
        if self.range.is_some() && !self.start(cx)? {
            return Err(StorageError::Internal(
                "a clustered scan of a collection keyed by no _id".into(),
            ));
        }
        self.start_oplog(cx)?;
        loop {
            if self.buf.is_empty() {
                if self.end
                    && self
                        .short_at
                        .is_some_and(|y| y != secantus_core::deadline::yields())
                {
                    self.end = false;
                    self.short_at = None;
                }
                if self.end {
                    return Ok(None);
                }
                let chunk = cx.read_ahead(self.chunk);
                let Some(rows) = cx.storage.records_after(
                    cx.db,
                    cx.coll,
                    self.after.clone(),
                    chunk,
                    self.backward,
                )?
                else {
                    return Err(StorageError::Internal("this store cannot stream".into()));
                };
                if !cx.write {
                    self.check_position(cx.storage, cx.db, cx.coll)?;
                }
                self.end = rows.len() < chunk;
                self.short_at = self.end.then(secantus_core::deadline::yields);
                let bytes: usize = rows.iter().map(|(_, blob)| blob.len()).sum();
                let fit = READ_AT_ONCE.saturating_mul(rows.len()) / bytes.max(1);
                self.chunk = (self.chunk * 2).min(CHUNK).min(fit.max(1));
                self.buf.extend(rows);
                if self.buf.is_empty() {
                    return Ok(None);
                }
            }
            let (rid, blob) = self.buf.pop_front().expect("a row is buffered");
            self.after = Some(rid.clone());
            self.seen = true;
            cx.docs += 1;
            self.t.docs += 1;
            if self.past(&rid) {
                // The first document past the end is read, and ends it: the
                // one work finds the end (measured 8.2.11).
                self.buf.clear();
                self.end = true;
                self.passed = true;
                return Ok(None);
            }
            self.t.own += 1;
            let keep = match &self.filter {
                None => true,
                Some(f) => cx.matches(&blob, f)?,
            };
            if keep {
                return Ok(Some(Member {
                    rid,
                    doc: Some(blob),
                    entry: None,
                    stale: false,
                    from_keys: false,
                }));
            }
            if cx.yielded()? {
                self.drop_read_ahead();
            }
        }
    }
}

/// An entry a FETCH read ahead: the member, its document as read (`None`:
/// gone), and where the scan stood before producing it.
struct Ahead {
    member: Member,
    blob: Option<Vec<u8>>,
    snap: Snap,
}

/// A SORT_MERGE's head: a child's next document and its sort key.
struct Head {
    key: Vec<Vec<u8>>,
    member: Member,
    child: usize,
}

impl HeapOrder for Head {
    fn heap_less(&self, other: &Self) -> bool {
        self.key > other.key
    }
}

/// A SORT_MERGE: one head per child, the least returned first.
struct Merge {
    /// The sort pattern: each field, and whether it is descending.
    pattern: Vec<(String, bool)>,
    inputs: Vec<Stage>,
    /// The children without a head, in the order they are worked.
    queue: Option<VecDeque<usize>>,
    heads: Heap<Head>,
    seen: HashSet<RecordId>,
    /// Each result is tested for a duplicate, as the plan says.
    dedup: bool,
    t: Tally,
}

/// A document's key under a sort pattern and a collation: each field's
/// value (null when missing) as the collation orders it.
fn collated_key(
    pattern: &[(String, bool)],
    blob: &[u8],
    collation: &Collation,
) -> Result<Vec<Vec<u8>>, StorageError> {
    let doc = secantus_core::bsondoc::from_bytes(blob).map_err(undecodable)?;
    Ok(pattern
        .iter()
        .map(|(field, descending)| {
            let value = secantus_core::get_path(&doc, field)
                .cloned()
                .unwrap_or(Bson::Null);
            let asc = sortkey::encode_sort_value(&value, Some(collation)).unwrap_or_default();
            if *descending {
                reversed_key(&asc)
            } else {
                asc
            }
        })
        .collect())
}

/// A member's key under a sort pattern (each field, and whether it is
/// descending), from the entry that found it.
fn pattern_key(pattern: &[(String, bool)], m: &Member) -> Vec<Vec<u8>> {
    let Some(entry) = &m.entry else {
        return Vec::new();
    };
    pattern
        .iter()
        .map(|(field, descending)| {
            let asc = entry
                .meta
                .fields
                .iter()
                .position(|f| f == field)
                .map(|at| entry.parts[at].clone())
                .unwrap_or_else(|| sortkey::encode_value(&Bson::Null, None).unwrap_or_default());
            if *descending {
                reversed_key(&asc)
            } else {
                asc
            }
        })
        .collect()
}

impl Merge {
    fn key_of(&self, m: &Member) -> Vec<Vec<u8>> {
        pattern_key(&self.pattern, m)
    }

    /// mongod's `isEOF`: every child at its end and every head handed out,
    /// which a SORT_MERGE knows without a work.
    fn is_eof(&self) -> bool {
        self.queue.as_ref().is_some_and(VecDeque::is_empty) && self.heads.is_empty()
    }

    /// Each child's work is the child's; each head handed out is a work of
    /// the merge's own.
    fn next(&mut self, cx: &mut Cx) -> Result<Option<Member>, StorageError> {
        if self.is_eof() {
            if !self.t.eof_work {
                self.t.eof_work = true;
                self.t.own += 1;
            }
            return Ok(None);
        }
        let mut queue = self
            .queue
            .take()
            .unwrap_or_else(|| (0..self.inputs.len()).collect());
        while let Some(&child) = queue.front() {
            let next = match self.inputs[child].next(cx) {
                Ok(next) => next,
                Err(e) => {
                    self.queue = Some(queue);
                    return Err(e);
                }
            };
            match next {
                Some(m) => {
                    if self.dedup {
                        self.t.dups_tested += 1;
                    }
                    if !self.seen.insert(m.rid.clone()) {
                        if self.dedup {
                            self.t.dups_dropped += 1;
                        }
                    } else {
                        queue.pop_front();
                        let key = self.key_of(&m);
                        self.heads.push(Head {
                            key,
                            member: m,
                            child,
                        });
                    }
                }
                None => {
                    queue.pop_front();
                }
            }
        }
        let top = self.heads.pop();
        if let Some(top) = &top {
            queue.push_back(top.child);
            self.t.own += 1;
            self.t.advanced += 1;
        }
        self.queue = Some(queue);
        Ok(top.map(|t| t.member))
    }
}

/// A `$near`'s search: mongod's `GeoNear2DStage` / `GeoNear2DSphereStage`,
/// run as the batches ask.
struct NearStage {
    search: Search<(RecordId, Vec<u8>)>,
    measure: Measure,
    /// The command's filter, which each document the search hands out is
    /// matched against (the rest of the query is a filter over what the
    /// stage returns).
    filter: Option<Matcher>,
    /// The collection as this batch's rings read it: read when the batch
    /// first reaches a ring, dropped at its end.
    held: Option<NearRows>,
    t: Tally,
}

/// What a `$near` ring reads: each document with its RecordId as payload.
type NearRows = Vec<Candidate<(RecordId, Vec<u8>)>>;

/// The collection as a `$near` ring reads it: every document as it is now,
/// read once a batch (nothing writes to it while a batch reads).
struct NearSource<'s, 'c, 'a> {
    cx: &'c Cx<'a>,
    measure: &'s Measure,
    held: &'s mut Option<NearRows>,
}

impl Source<(RecordId, Vec<u8>)> for NearSource<'_, '_, '_> {
    type Error = StorageError;

    fn candidates(&mut self) -> Result<&[Candidate<(RecordId, Vec<u8>)>], StorageError> {
        if self.held.is_none() {
            let Some(rows) =
                self.cx
                    .storage
                    .collection_at_most(self.cx.db, self.cx.coll, usize::MAX)?
            else {
                return Err(StorageError::Internal("this store cannot stream".into()));
            };
            let mut out = Vec::with_capacity(rows.len());
            for (place, (rid, blob)) in rows.into_iter().enumerate() {
                let doc = secantus_core::bsondoc::from_bytes(&blob).map_err(undecodable)?;
                // The search orders ties and drops repeats by an integer
                // (`Candidate::rid`); the rows come in RecordId order, so
                // their place orders and distinguishes them exactly as
                // their RecordIds do, whatever kind they are. The real
                // RecordId rides in the payload to the member it makes.
                out.push(self.measure.candidate(place as i64 + 1, &doc, (rid, blob)));
            }
            *self.held = Some(out);
        }
        Ok(self.held.as_deref().unwrap_or(&[]))
    }
}

/// A stage of the plan, as the stream runs it.
enum Stage {
    /// A point read through a unique index (`EXPRESS_IXSCAN`, `IDHACK`):
    /// the one document whose key is the value, one key and one document
    /// examined when it is there, none when it is not.
    Point {
        filter: Document,
        done: bool,
        /// The read counts a key: not a clustered collection's, whose
        /// documents are found by `_id` in the table itself.
        keyed: bool,
        t: Tally,
    },
    Coll(CollScan),
    Ix(Box<IndexScan>),
    /// Reads each document: `counted` unless the plan is covered. The
    /// topmost FETCH over an index scan reads its documents a chunk at a
    /// time (`ahead`), no more than the batch can still take, and gives back
    /// at a yield what it did not hand out.
    Fetch {
        filter: Option<Matcher>,
        input: Box<Stage>,
        counted: bool,
        ahead: Option<VecDeque<Ahead>>,
        /// How many documents of the size of those last read ahead come to
        /// [`READ_AT_ONCE`].
        fit: usize,
        t: Tally,
    },
    Skip {
        left: i64,
        input: Box<Stage>,
        t: Tally,
    },
    Or {
        inputs: Vec<Stage>,
        pos: usize,
        seen: HashSet<RecordId>,
        t: Tally,
    },
    Merge(Box<Merge>),
    /// A blocking sort of index keys below the FETCH: everything is read
    /// and sorted for the first batch, and each document fetched as a batch
    /// reaches it (mongod 8.2.11: one deleted since is not returned, one
    /// whose key moved is dropped, one changed otherwise is as it is now).
    SortKeys {
        pattern: Vec<(String, bool)>,
        limit: Option<i64>,
        input: Box<Stage>,
        sorted: Option<VecDeque<Member>>,
        /// The command's collation: the keys' values compare under it, as
        /// mongod's sort compares them whatever the index's collation.
        collation: Option<Collation>,
        budget: Option<(secantus_core::memlimit::Budgets, bool)>,
        /// The spec of a covered projection below it: its sorter holds the
        /// documents that projection builds of the keys, not the keys
        /// (`SORT <- PROJECTION_COVERED <- IXSCAN`, RM-473).
        covered: Option<Document>,
        t: Tally,
        /// What its sorter counted (`totalDataSizeSorted`).
        report: Option<Box<secantus_core::memlimit::SpillReport>>,
    },
    /// A blocking sort of whole documents above the FETCH: every document
    /// read, and examined, for the first batch, then sorted -- documents
    /// that compare equal in the order they came -- and handed out as each
    /// batch asks, as they were read (mongod's `SORT` holds them).
    SortDocs {
        pattern: Document,
        limit: Option<i64>,
        input: Box<Stage>,
        sorted: Option<VecDeque<Member>>,
        collation: Option<Collation>,
        budget: Option<(secantus_core::memlimit::Budgets, bool)>,
        /// The projection below the sort, and the command's filter its
        /// positional `$` reads: the sorter holds the projected documents.
        project: Option<Projected>,
        /// A `default` sort: it holds each document as the working-set
        /// member it was read in, its RecordId beside it (RM-472, RM-577).
        keeps_metadata: bool,
        /// The stages a slot-based sort's rows go to.
        rows_for: Option<Vec<Bson>>,
        t: Tally,
        /// What its sorter counted (`totalDataSizeSorted`, the spills).
        report: Option<Box<secantus_core::memlimit::SpillReport>>,
        /// Every document it took in, in the order it took them, when asked
        /// for ([`Options::keep_sort_input`]).
        kept: Option<Vec<Vec<u8>>>,
        /// What it took in before it sorts ([`Stream::outgrows`]).
        taken: Vec<Member>,
        /// The sort of an input past [`LARGE`], which its sorter holds to
        /// its budget; `None` where what it hands out needs more of each
        /// document than that sorter keeps (its index key).
        outside: Option<Outside>,
    },
    Near(Box<NearStage>),
}

/// How many bytes of documents a blocking stage takes in before it runs held
/// to its budget in this process's memory too, as mongod's stage runs from
/// its first document. Below it the whole input is held, and every count
/// mongod reports of the stage worked out from it.
pub(crate) const LARGE: usize = 16 << 20;

/// An empty BSON document: its length, and its terminator.
pub(crate) const EMPTY: [u8; 5] = [5, 0, 0, 0, 0];

/// A blocking sort of documents whose input is not held.
#[derive(Default)]
enum Outside {
    /// The input has not outgrown [`LARGE`].
    #[default]
    Not,
    Sorted(Box<(pulled::Sort, secantus_core::sorter::Sorted)>),
}

impl Outside {
    fn next(&mut self) -> Result<Option<Member>, StorageError> {
        let Outside::Sorted(sorted) = self else {
            return Ok(None);
        };
        let (sort, sorted) = sorted.as_mut();
        let row = sort.next(sorted).map_err(sort_fault)?;
        let (doc, rid) = match row {
            None => return Ok(None),
            Some(pulled::Row::Raw(doc)) => (doc, RecordId::Long(0)),
            Some(pulled::Row::Read(doc, rid)) => (doc, rid),
            Some(pulled::Row::Doc(row)) => {
                let mut doc = Vec::new();
                secantus_core::bsondoc::write(&row, &mut doc).map_err(undecodable)?;
                (doc, RecordId::Long(0))
            }
        };
        Ok(Some(Member {
            rid,
            doc: Some(doc),
            entry: None,
            stale: false,
            from_keys: false,
        }))
    }
}

/// A projection below a blocking sort: its spec, and the query a positional
/// path in it reads.
pub(crate) type Projected = Box<(Document, Option<Document>)>;

/// Whether a projection of a document it already projected leaves it as it
/// is: it only keeps fields by name, or only leaves them out.
pub(crate) fn projects_once(spec: &Document) -> bool {
    fn plain(v: &Bson) -> bool {
        match v {
            Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => true,
            Bson::Document(d) => {
                !d.is_empty() && d.iter().all(|(k, v)| !k.starts_with('$') && plain(v))
            }
            _ => false,
        }
    }
    spec.iter().all(|(k, v)| !k.contains('$') && plain(v))
}

/// The next document `input` gives, read when no stage below read it.
fn next_read(input: &mut Stage, cx: &mut Cx) -> Result<Option<Member>, StorageError> {
    while let Some(mut m) = input.next(cx)? {
        if m.doc.is_none() {
            match cx.read(m.rid.clone())? {
                Some(blob) => m.doc = Some(blob),
                None => continue,
            }
        }
        return Ok(Some(m));
    }
    Ok(None)
}

/// [`sort_members`] of an input too large to hold: `taken`, then the rest of
/// `input`, each given to the sorter as it is read.
#[allow(clippy::too_many_arguments)]
fn sort_outside(
    cx: &mut Cx,
    taken: Vec<Member>,
    input: &mut Stage,
    pattern: &Document,
    limit: Option<i64>,
    collation: Option<&Collation>,
    (budgets, disk): (secantus_core::memlimit::Budgets, bool),
    project: Option<&(Document, Option<Document>)>,
    keeps_metadata: bool,
    rows_for: Option<&[Bson]>,
) -> Result<(Outside, secantus_core::memlimit::SpillReport), StorageError> {
    let top = limit.filter(|n| *n > 0).map(|n| n as usize);
    let before = secantus_core::memlimit::report();
    let _disk = secantus_core::memlimit::allow_disk_use(disk);
    let _budgets = secantus_core::memlimit::with_budgets(budgets);
    let _collation = secantus_core::collation::activate(collation);
    let members = keeps_metadata && project.is_none() && super::order::plain_sort(pattern);
    let sort = match rows_for {
        Some(after) => pulled::Sort::of_rows(pattern, top, after),
        None => pulled::Sort::of_query(pattern, top, members),
    }
    .map_err(sort_fault)?;
    let cmp = |a: &[Bson], b: &[Bson]| sort.compare(a, b);
    let mut sorting = pulled::Sorting::new(&sort, &cmp);
    let mut taken = taken.into_iter();
    loop {
        let Some(m) = (match taken.next() {
            Some(m) => Some(m),
            None => next_read(input, cx)?,
        }) else {
            break;
        };
        if cx.yielded()? {
            if let Some(keys) = input.yield_now() {
                cx.keys = keys;
            }
        }
        let Some(blob) = m.doc else { continue };
        secantus_core::deadline::check_memory().map_err(|_| out_of_time())?;
        let added = match project {
            Some((spec, query)) if sort.takes_raw() => {
                let doc = secantus_core::bsondoc::from_bytes(&blob).map_err(undecodable)?;
                let held = secantus_core::projection::apply_projection(&doc, spec, query.as_ref())
                    .map_err(fault)?;
                sorting.add_projected(&doc, blob, &held, projects_once(spec))
            }
            _ if members => {
                let doc = secantus_core::bsondoc::from_bytes(&blob).map_err(undecodable)?;
                sorting.add_member(&doc, &m.rid)
            }
            _ if sort.takes_raw() => sorting.add_raw(blob),
            _ => {
                let doc = secantus_core::bsondoc::from_bytes(&blob).map_err(undecodable)?;
                sorting.add(vec![doc], None)
            }
        };
        added.map_err(sort_fault)?;
    }
    let sorted = sorting.finish().map_err(sort_fault)?;
    let report = secantus_core::memlimit::report().less(&before);
    Ok((Outside::Sorted(Box::new((sort, sorted))), report))
}

/// A sort's refusal (292 past its budget) as the executor reports it.
fn sort_fault(f: secantus_core::fallback::Fallback) -> StorageError {
    match f.as_mongo() {
        Some((code, msg)) => StorageError::WriteError {
            code,
            errmsg: msg.to_string(),
            exec: true,
        },
        None => fault(f),
    }
}

/// A member's sort key values and the values of its index key.
type MemberValues = (Vec<Bson>, Vec<Bson>);

/// What mongod's sort of index keys holds of `m`: its sort key's values,
/// and the values of the index key it was found at, read from `blob`, its
/// document -- of a multikey field, the element the entry keys. Under a
/// `collation` the sort key holds each string's collation key, as mongod's
/// does (`getCollationComparisonKey`, RM-555). `None`: `m` was found at no
/// index entry.
fn member_values(
    pattern: &[(String, bool)],
    m: &Member,
    blob: &[u8],
    collation: Option<&Collation>,
) -> Result<Option<MemberValues>, StorageError> {
    let Some(entry) = &m.entry else {
        return Ok(None);
    };
    let doc = secantus_core::bsondoc::from_bytes(blob).map_err(undecodable)?;
    let meta = &entry.meta;
    // The document's key at this entry, or its first where none is.
    let values: Vec<Bson> = entry_values(meta, &doc, &entry.parts, |_| true).unwrap_or_else(|| {
        let paths: Vec<&str> = meta.fields.iter().map(String::as_str).collect();
        secantus_core::index_keys::key_tuples(&doc, &paths, meta.sparse)
            .into_iter()
            .next()
            .unwrap_or_else(|| vec![Bson::Null; paths.len()])
    });
    let sort_key: Vec<Bson> = pattern
        .iter()
        .map(|(field, _)| {
            meta.fields
                .iter()
                .position(|f| f == field)
                .map_or(Bson::Null, |at| values[at].clone())
        })
        .map(|v| match collation {
            Some(c) => secantus_core::collation::comparison_key(&v, c),
            None => v,
        })
        .collect();
    Ok(Some((sort_key, values)))
}

/// Sort `all` by `pattern` as mongod's `SORT` does, holding it to its
/// memory budget (a sort past it without `allowDiskUse` is refused, 292),
/// documents that compare equal where its sorter leaves them; with what the
/// sorter counted, when it ran one.
#[allow(clippy::too_many_arguments)]
fn sort_members(
    cx: &Cx,
    all: Vec<Member>,
    pattern: &Document,
    limit: Option<i64>,
    collation: Option<&Collation>,
    budget: Option<(secantus_core::memlimit::Budgets, bool)>,
    project: Option<&(Document, Option<Document>)>,
    keeps_metadata: bool,
    rows_for: Option<&[Bson]>,
) -> Result<
    (
        VecDeque<Member>,
        Option<secantus_core::memlimit::SpillReport>,
    ),
    StorageError,
> {
    let top = limit.filter(|n| *n > 0).map(|n| n as usize);
    let mut report = None;
    let mut placed = None;
    if let Some((budgets, disk)) = budget {
        let before = secantus_core::memlimit::report();
        let _disk = secantus_core::memlimit::allow_disk_use(disk);
        let _budgets = secantus_core::memlimit::with_budgets(budgets);
        let _collation = secantus_core::collation::activate(collation);
        let decoded: Vec<Document> = all
            .iter()
            .filter_map(|m| m.doc.as_deref())
            .map(|b| {
                secantus_core::deadline::check_memory().map_err(|_| out_of_time())?;
                let doc = secantus_core::bsondoc::from_bytes(b).map_err(undecodable)?;
                match project {
                    Some((spec, query)) => {
                        secantus_core::projection::apply_projection(&doc, spec, query.as_ref())
                            .map_err(fault)
                    }
                    None => Ok(doc),
                }
            })
            .collect::<Result<_, _>>()?;
        let places = if keeps_metadata && project.is_none() && super::order::plain_sort(pattern) {
            // A `default` sort: RID_AND_OBJ members (RM-577).
            let rids = all
                .iter()
                .filter(|m| m.doc.is_some())
                .map(|m| m.rid.clone());
            secantus_core::sorter::sort_rid_objs(
                decoded.into_iter().zip(rids).collect(),
                pattern,
                None,
                budgets.sort,
                top,
            )
        } else {
            match rows_for {
                Some(after) => pulled::Sort::of_rows(pattern, top, after),
                None => pulled::Sort::of_query(pattern, top, false),
            }
            .and_then(|sort| {
                let spec = Bson::Document(pattern.clone());
                secantus_core::sorter::sort_documents_placed(decoded, &spec, &sort.sizing(), top)
            })
            .map(|(_, places)| places)
        }
        .map_err(sort_fault)?;
        let counted = secantus_core::memlimit::report().less(&before);
        // Merged from runs, documents that compare equal come in the runs'
        // order. (Below, a document is counted as `project` leaves it, and
        // ordered as it was read, which is the same key.)
        placed = (counted.sort_spills > 0).then_some(places);
        report = Some(counted);
    }
    let blobs: Vec<&[u8]> = all
        .iter()
        .map(|m| m.doc.as_deref().unwrap_or(&[]))
        .collect();
    let (mut order, tied) = match placed {
        Some(places) => (places, Vec::new()),
        None => cx.storage.sort_permutation(&blobs, pattern, collation)?,
    };
    if tied.iter().any(|t| *t) {
        // No limit: mongod's sorter's `std::sort` (RM-312); a limit: its
        // top-k heap (RM-860).
        let arrival: Vec<usize> = (0..all.len()).collect();
        order = match top {
            None => super::order::std_sorted(&arrival, &order, &tied),
            Some(k) => super::order::top_k_sorted(&arrival, &order, &tied, k),
        };
    }
    let mut slots: Vec<Option<Member>> = all.into_iter().map(Some).collect();
    let mut out: VecDeque<Member> = order
        .into_iter()
        .filter_map(|at| slots.get_mut(at).and_then(Option::take))
        .collect();
    if let Some(n) = top {
        out.truncate(n);
    }
    Ok((out, report))
}

/// A stage that hands its works down reached its end: in the work that
/// found its input's end, which is the input's own unless the input knew
/// it was at its end without a work (a SORT_MERGE).
fn ended(t: &mut Tally, input: &Stage) {
    if !t.eof_work {
        t.eof_work = true;
        if !input.tally().eof_work {
            t.own += 1;
        }
    }
}

/// A FETCH yields ([`Stage::yield_now`]): the entries it read ahead go back
/// to its scan.
fn yield_fetch(input: &mut Stage, ahead: &mut Option<VecDeque<Ahead>>) -> Option<i64> {
    if let (Some(queue), Stage::Ix(scan)) = (ahead.as_mut(), &mut *input) {
        if let Some(first) = queue.pop_front() {
            let keys = first.snap.keys;
            let unread: Vec<RecordId> = std::iter::once(first.member.rid)
                .chain(queue.drain(..).map(|a| a.member.rid))
                .collect();
            scan.rewind(first.snap, &unread);
            return Some(keys);
        }
    }
    input.yield_children();
    None
}

/// A SORT's next result: each one handed out is a work of its own, and so
/// is the one that finds none left.
fn sorted_next(sorted: &mut Option<VecDeque<Member>>, t: &mut Tally) -> Option<Member> {
    let next = sorted.as_mut().and_then(VecDeque::pop_front);
    if next.is_some() {
        t.own += 1;
    } else if !t.eof_work {
        t.own += 1;
        t.eof_work = true;
    }
    next
}

impl Stage {
    /// The stage's tally; `None` for a scan, which keeps its own.
    fn tally_mut(&mut self) -> &mut Tally {
        match self {
            Stage::Point { t, .. }
            | Stage::Fetch { t, .. }
            | Stage::Skip { t, .. }
            | Stage::Or { t, .. }
            | Stage::SortKeys { t, .. }
            | Stage::SortDocs { t, .. } => t,
            Stage::Merge(m) => &mut m.t,
            Stage::Coll(s) => &mut s.t,
            Stage::Ix(s) => &mut s.t,
            Stage::Near(n) => &mut n.t,
        }
    }

    fn tally(&self) -> &Tally {
        match self {
            Stage::Point { t, .. }
            | Stage::Fetch { t, .. }
            | Stage::Skip { t, .. }
            | Stage::Or { t, .. }
            | Stage::SortKeys { t, .. }
            | Stage::SortDocs { t, .. } => t,
            Stage::Merge(m) => &m.t,
            Stage::Coll(s) => &s.t,
            Stage::Ix(s) => &s.t,
            Stage::Near(n) => &n.t,
        }
    }

    /// The scan of the collection below read past its far end.
    fn passed_end(&self) -> bool {
        match self {
            Stage::Coll(scan) => scan.passed,
            Stage::Fetch { input, .. } | Stage::Skip { input, .. } => input.passed_end(),
            _ => false,
        }
    }

    /// The works a scan of the oplog below waited in.
    fn waited(&self) -> i64 {
        match self {
            Stage::Coll(scan) => scan.t.need_yield,
            Stage::Fetch { input, .. }
            | Stage::Skip { input, .. }
            | Stage::SortKeys { input, .. }
            | Stage::SortDocs { input, .. } => input.waited(),
            Stage::Point { .. }
            | Stage::Ix(_)
            | Stage::Near(_)
            | Stage::Or { .. }
            | Stage::Merge(_) => 0,
        }
    }

    /// mongod's `isEOF` for the stage: a scan, an OR or a SORT once a work
    /// found its end; a FETCH or a SKIP when its input is; a SORT_MERGE
    /// once every child is at its end and every head handed out.
    fn is_eof(&self) -> bool {
        match self {
            Stage::Point { done, .. } => *done,
            Stage::Coll(_) | Stage::Ix(_) | Stage::SortKeys { .. } | Stage::SortDocs { .. } => {
                self.tally().eof_work
            }
            Stage::Fetch { input, ahead, .. } => {
                ahead.as_ref().is_none_or(VecDeque::is_empty) && input.is_eof()
            }
            Stage::Skip { input, .. } => input.is_eof(),
            Stage::Or { inputs, pos, .. } => *pos >= inputs.len(),
            Stage::Merge(m) => m.is_eof(),
            Stage::Near(n) => n.search.counts().is_eof,
        }
    }

    fn next(&mut self, cx: &mut Cx) -> Result<Option<Member>, StorageError> {
        match self {
            // The scans time their own calls.
            Stage::Coll(scan) => return scan.next(cx),
            Stage::Ix(scan) => return scan.next(cx),
            Stage::Merge(merge) => {
                let started = coarse_ms();
                let out = merge.next(cx);
                merge.t.millis += coarse_ms() - started;
                return out;
            }
            _ => {}
        }
        let started = coarse_ms();
        let out = self.step(cx);
        let t = self.tally_mut();
        if let Ok(Some(_)) = &out {
            t.advanced += 1;
        }
        t.millis += coarse_ms() - started;
        out
    }

    /// One result of the stage's, counted by [`Self::next`].
    fn step(&mut self, cx: &mut Cx) -> Result<Option<Member>, StorageError> {
        match self {
            Stage::Point {
                filter,
                done,
                keyed,
                t,
            } => {
                if *done {
                    return Ok(None);
                }
                *done = true;
                // A clustered collection's `_id` is its record's key, which
                // `matching_rows` does not offer (RM-816).
                let id = filter
                    .get_document("_id")
                    .ok()
                    .and_then(|p| p.get("$eq"))
                    .filter(|_| !*keyed);
                let found = if let Some(id) = id {
                    let Some(rid) = cx.storage.cluster_key(cx.db, cx.coll, id)? else {
                        return Err(StorageError::Internal(
                            "a clustered lookup in a collection keyed by no _id".into(),
                        ));
                    };
                    cx.read(rid.clone())?.map(|blob| (rid, blob))
                } else {
                    let Some(matched) = cx
                        .storage
                        .matching_rows(cx.db, cx.coll, filter, None, None, cx.vars)?
                    else {
                        return Err(StorageError::Internal("this store cannot stream".into()));
                    };
                    matched.rows.into_iter().next()
                };
                let Some((rid, blob)) = found else {
                    return Ok(None);
                };
                cx.keys += i64::from(*keyed);
                cx.docs += 1;
                t.keys += i64::from(*keyed);
                t.docs += 1;
                Ok(Some(Member {
                    rid,
                    doc: Some(blob),
                    entry: None,
                    stale: false,
                    from_keys: false,
                }))
            }
            Stage::Coll(_) | Stage::Ix(_) | Stage::Merge(_) => {
                unreachable!("counted by Stage::next")
            }
            Stage::Near(n) => {
                let NearStage {
                    search,
                    measure,
                    filter,
                    held,
                    t,
                } = n.as_mut();
                let before = search.counts();
                let out = {
                    let mut source = NearSource {
                        cx: &*cx,
                        measure,
                        held,
                    };
                    loop {
                        t.own += 1;
                        let Some((_place, (rid, blob))) = search.next(&mut source)? else {
                            t.eof_work = true;
                            break None;
                        };
                        if let Some(f) = filter.as_ref() {
                            if !source.cx.matches(&blob, f)? {
                                continue;
                            }
                        }
                        break Some(Member {
                            rid,
                            doc: Some(blob),
                            entry: None,
                            stale: false,
                            from_keys: false,
                        });
                    }
                };
                let after = search.counts();
                let keys = after.keys_examined - before.keys_examined;
                let docs = after.docs_examined - before.docs_examined;
                // The density estimator's keys count on the operation's line
                // and not in explain's stages, as mongod's do (RM-363).
                cx.keys += keys + (after.search_keys - before.search_keys);
                cx.docs += docs;
                t.keys += keys;
                t.docs += docs;
                Ok(out)
            }
            Stage::Fetch {
                filter,
                input,
                counted,
                ahead,
                fit,
                t,
            } => {
                // Its input at its end: the work that finds it there. The
                // FETCH a covered plan has here is no stage of mongod's: the
                // projection above works its input whatever it is at (its
                // SORT_MERGE spends a work finding itself at its end,
                // measured 8.2.11).
                if *counted && ahead.as_ref().is_none_or(VecDeque::is_empty) && input.is_eof() {
                    ended(t, input);
                    return Ok(None);
                }
                let mut worked = false;
                loop {
                    if worked && cx.yielded()? {
                        if let Some(keys) = yield_fetch(input, ahead) {
                            cx.keys = keys;
                        }
                    }
                    worked = true;
                    if let (Some(queue), Stage::Ix(scan)) = (ahead.as_mut(), input.as_mut()) {
                        if queue.is_empty() {
                            let room = cx
                                .read_ahead(match cx.want {
                                    0 => CHUNK,
                                    n => n.min(CHUNK),
                                })
                                .min(*fit);
                            let mut members = Vec::with_capacity(room);
                            while members.len() < room {
                                let snap = scan.snapshot(cx.keys);
                                match scan.next(cx)? {
                                    Some(m) => members.push((m, snap)),
                                    None => break,
                                }
                            }
                            if members.is_empty() {
                                ended(t, input);
                                return Ok(None);
                            }
                            let rids: Vec<RecordId> =
                                members.iter().map(|(m, _)| m.rid.clone()).collect();
                            let Some(found) = cx.storage.records_by_id(cx.db, cx.coll, &rids)?
                            else {
                                return Err(StorageError::Internal(
                                    "this store cannot stream".into(),
                                ));
                            };
                            let bytes: usize = found.iter().flatten().map(Vec::len).sum();
                            *fit = (READ_AT_ONCE.saturating_mul(found.len()) / bytes.max(1)).max(1);
                            for ((member, snap), blob) in members.into_iter().zip(found) {
                                queue.push_back(Ahead { member, blob, snap });
                            }
                        }
                        let Some(Ahead {
                            mut member, blob, ..
                        }) = queue.pop_front()
                        else {
                            return Ok(None);
                        };
                        let Some(blob) = blob else { continue };
                        if *counted {
                            cx.docs += 1;
                            t.docs += 1;
                        }
                        if let Some(f) = filter.as_ref() {
                            if !cx.matches(&blob, f)? {
                                continue;
                            }
                        }
                        member.doc = Some(blob);
                        member.from_keys = !*counted;
                        return Ok(Some(member));
                    }
                    let Some(mut m) = input.next(cx)? else {
                        // The projection above a covered plan works its
                        // input again, which finds itself at its end.
                        if !*counted && !input.tally().eof_work {
                            input.next(cx)?;
                        }
                        ended(t, input);
                        return Ok(None);
                    };
                    if m.doc.is_none() {
                        // The FETCH a covered plan has here reads what
                        // mongod answers from the key (RM-569).
                        m.from_keys = !*counted;
                        let Some(blob) = cx.read(m.rid.clone())? else {
                            continue;
                        };
                        // An entry held over a yield is fetched only if the
                        // document still has its key (mongod drops it).
                        if m.stale {
                            if let Some(entry) = &m.entry {
                                if !holds_entry(entry, &blob)? {
                                    continue;
                                }
                            }
                        }
                        if *counted {
                            cx.docs += 1;
                            t.docs += 1;
                        }
                        m.doc = Some(blob);
                    } else if *counted {
                        // A FETCH above an OR whose branches fetched their
                        // documents examines each again: mongod 8.2.11
                        // counts 400 for `{$or: [...], z: null}` whose
                        // branches read 200 (RM-972).
                        cx.docs += 1;
                        t.docs += 1;
                        t.held += 1;
                    }
                    if let (Some(f), Some(blob)) = (filter.as_ref(), m.doc.as_ref()) {
                        if !cx.matches(blob, f)? {
                            continue;
                        }
                    }
                    return Ok(Some(m));
                }
            }
            Stage::Skip { left, input, t } => {
                if input.is_eof() {
                    ended(t, input);
                    return Ok(None);
                }
                while *left > 0 {
                    if input.next(cx)?.is_none() {
                        ended(t, input);
                        return Ok(None);
                    }
                    *left -= 1;
                }
                let next = input.next(cx)?;
                if next.is_none() {
                    ended(t, input);
                }
                Ok(next)
            }
            Stage::Or {
                inputs,
                pos,
                seen,
                t,
            } => {
                while *pos < inputs.len() {
                    match inputs[*pos].next(cx)? {
                        Some(m) => {
                            // mongod's OR tests every result for a duplicate.
                            t.dups_tested += 1;
                            if seen.insert(m.rid.clone()) {
                                return Ok(Some(m));
                            }
                            t.dups_dropped += 1;
                        }
                        None => {
                            *pos += 1;
                            if *pos == inputs.len() {
                                // The last child's end is the OR's.
                                ended(t, &inputs[*pos - 1]);
                            }
                        }
                    }
                }
                Ok(None)
            }
            Stage::SortKeys {
                pattern,
                limit,
                input,
                sorted,
                collation,
                budget,
                covered,
                t,
                report,
            } => {
                if sorted.is_none() {
                    let mut all: Vec<(Vec<Vec<u8>>, Member, Option<MemberValues>)> = Vec::new();
                    while let Some(m) = input.next(cx)? {
                        // The values the keys hold, to compare under the
                        // collation and to count as the sorter does: read
                        // from the document as it is at the sort (a key
                        // here does not keep its value's type), which is
                        // no FETCH of mongod's, so not counted.
                        let blob = if collation.is_some() || budget.is_some() {
                            cx.read(m.rid.clone())?
                        } else {
                            None
                        };
                        let key = match (collation.as_ref(), blob.as_deref()) {
                            (Some(c), Some(b)) => collated_key(pattern, b, c)?,
                            _ => pattern_key(pattern, &m),
                        };
                        let values = match (budget.is_some(), blob.as_deref()) {
                            (true, Some(b)) => member_values(pattern, &m, b, collation.as_ref())?,
                            _ => None,
                        };
                        all.push((key, m, values));
                        if cx.yielded()? {
                            if let Some(keys) = input.yield_now() {
                                cx.keys = keys;
                            }
                            for (_, held, _) in &mut all {
                                held.stale = held.doc.is_none();
                            }
                        }
                    }
                    let top = limit.filter(|n| *n > 0).map(|n| n as usize);
                    let mut placed = None;
                    if let Some((budgets, disk)) = budget {
                        // mongod's sorter takes the members in the order
                        // they came, each serialized as its working set
                        // member when it spills (RM-475).
                        let before = secantus_core::memlimit::report();
                        let _disk = secantus_core::memlimit::allow_disk_use(*disk);
                        let none = Document::new();
                        let descending: Vec<bool> = pattern.iter().map(|(_, d)| *d).collect();
                        let places = if let Some(spec) = covered.as_ref() {
                            // The documents the covered projection builds
                            // of the keys, OWNED_OBJ members (RM-473).
                            let members = all
                                .iter()
                                .map(|(_, m, values)| {
                                    let (sort_key, index_key) = values.clone().unwrap_or_default();
                                    let key_pattern =
                                        m.entry.as_ref().map_or(&none, |e| &e.meta.key);
                                    secantus_core::sorter::OwnedObjMember {
                                        sort_key,
                                        doc: secantus_core::projection::covered_document(
                                            key_pattern,
                                            &index_key,
                                            spec,
                                        ),
                                    }
                                })
                                .collect();
                            secantus_core::sorter::sort_owned_objs(
                                members,
                                &descending,
                                budgets.sort,
                                top,
                            )
                        } else {
                            // Each index's id: its place among those the
                            // plan's scans registered, which an OR's children
                            // do in the order they are read.
                            let mut registered: Vec<&str> = Vec::new();
                            let members = all
                                .iter()
                                .map(|(_, m, values)| {
                                    let (sort_key, index_key) = values.clone().unwrap_or_default();
                                    let (key_pattern, index_id) = match &m.entry {
                                        Some(e) => {
                                            let name = e.meta.name.as_str();
                                            let at = registered
                                                .iter()
                                                .position(|n| *n == name)
                                                .unwrap_or_else(|| {
                                                    registered.push(name);
                                                    registered.len() - 1
                                                });
                                            (&e.meta.key, at as u32)
                                        }
                                        None => (&none, 0),
                                    };
                                    secantus_core::sorter::IndexKeyMember {
                                        sort_key,
                                        key_pattern,
                                        index_key,
                                        index_id,
                                        rid: m.rid.clone(),
                                    }
                                })
                                .collect();
                            secantus_core::sorter::sort_index_keys(
                                members,
                                &descending,
                                budgets.sort,
                                top,
                            )
                        }
                        .map_err(sort_fault)?;
                        let counted = secantus_core::memlimit::report().less(&before);
                        placed = (counted.sort_spills > 0).then_some(places);
                        *report = Some(Box::new(counted));
                    }
                    // Keys that compare equal are where mongod's sorter
                    // leaves them (RM-312, RM-860).
                    let cmp = |a: usize, b: usize| all[a].0.cmp(&all[b].0);
                    let order = match (placed, top) {
                        (Some(places), _) => places,
                        (None, Some(k)) => secantus_core::sorter::top_k_order(all.len(), k, &cmp),
                        (None, None) => secantus_core::sorter::std_sort_order(all.len(), &cmp),
                    };
                    let mut slots: Vec<Option<_>> = all.into_iter().map(Some).collect();
                    let all: Vec<_> = order
                        .into_iter()
                        .filter_map(|at| slots[at].take())
                        .collect();
                    *sorted = Some(all.into_iter().map(|(_, m, _)| m).collect());
                }
                Ok(sorted_next(sorted, t))
            }
            Stage::SortDocs {
                pattern,
                limit,
                input,
                sorted,
                collation,
                budget,
                project,
                keeps_metadata,
                rows_for,
                t,
                report,
                kept,
                taken,
                outside,
            } => {
                if sorted.is_none() {
                    let mut all: Vec<Member> = std::mem::take(taken);
                    let mut bytes = 0;
                    while let Some(m) = next_read(input, cx)? {
                        bytes += m.doc.as_ref().map_or(0, Vec::len);
                        all.push(m);
                        if cx.yielded()? {
                            if let Some(keys) = input.yield_now() {
                                cx.keys = keys;
                            }
                        }
                        if bytes < LARGE {
                            continue;
                        }
                        if let (Some(out), Some(budget), None) =
                            (outside.as_mut(), budget.as_ref(), kept.as_ref())
                        {
                            let counted;
                            (*out, counted) = sort_outside(
                                cx,
                                std::mem::take(&mut all),
                                input,
                                pattern,
                                *limit,
                                collation.as_ref(),
                                *budget,
                                project.as_deref(),
                                *keeps_metadata,
                                rows_for.as_deref(),
                            )?;
                            *report = Some(Box::new(counted));
                            *sorted = Some(VecDeque::new());
                            break;
                        }
                    }
                    if sorted.is_none() {
                        if let Some(kept) = kept {
                            for doc in all.iter().filter_map(|m| m.doc.as_ref()) {
                                secantus_core::deadline::check_memory()
                                    .map_err(|_| out_of_time())?;
                                kept.push(doc.clone());
                            }
                        }
                        let (out, counted) = sort_members(
                            cx,
                            all,
                            pattern,
                            *limit,
                            collation.as_ref(),
                            *budget,
                            project.as_deref(),
                            *keeps_metadata,
                            rows_for.as_deref(),
                        )?;
                        *sorted = Some(out);
                        *report = counted.map(Box::new);
                    }
                }
                if let Some(out) = outside {
                    let _collation = secantus_core::collation::activate(collation.as_ref());
                    if let Some(m) = out.next()? {
                        t.own += 1;
                        return Ok(Some(m));
                    }
                }
                Ok(sorted_next(sorted, t))
            }
        }
    }

    /// The end of a batch: what was read ahead is dropped, positions and
    /// held heads kept (the heads to be checked when fetched). A FETCH that
    /// read ahead rewinds its scan, and answers the batch's keys examined
    /// before it read the entries it gives back.
    fn yield_now(&mut self) -> Option<i64> {
        if let Stage::Fetch { input, ahead, .. } = self {
            return yield_fetch(input, ahead);
        }
        self.yield_children();
        None
    }

    /// [`CollScan::check_position`] for every scan of the collection below.
    fn check_position(
        &self,
        storage: &dyn Storage,
        db: &str,
        coll: &str,
    ) -> Result<(), StorageError> {
        let check = |s: &Stage| s.check_position(storage, db, coll);
        match self {
            Stage::Coll(scan) => scan.check_position(storage, db, coll),
            Stage::Point { .. } | Stage::Ix(_) | Stage::Near(_) => Ok(()),
            Stage::Fetch { input, .. }
            | Stage::Skip { input, .. }
            | Stage::SortKeys { input, .. }
            | Stage::SortDocs { input, .. } => check(input),
            Stage::Or { inputs, .. } => inputs.iter().try_for_each(check),
            Stage::Merge(merge) => merge.inputs.iter().try_for_each(check),
        }
    }

    fn yield_children(&mut self) {
        match self {
            Stage::Point { .. } => {}
            // What the rings read is read again by the next ring; the queue
            // keeps what it buffered.
            Stage::Near(n) => n.held = None,
            Stage::Coll(scan) => scan.drop_read_ahead(),
            Stage::Ix(scan) => {
                scan.buf.clear();
                scan.end = false;
            }
            Stage::Fetch { input, .. } | Stage::Skip { input, .. } => input.yield_children(),
            Stage::Or { inputs, .. } => inputs.iter_mut().for_each(Stage::yield_children),
            Stage::Merge(merge) => {
                merge.inputs.iter_mut().for_each(Stage::yield_children);
                for h in merge.heads.iter_mut() {
                    h.member.stale = h.member.doc.is_none();
                }
            }
            Stage::SortKeys { input, sorted, .. } => {
                input.yield_children();
                for m in sorted.iter_mut().flatten() {
                    m.stale = m.doc.is_none();
                }
            }
            // The sorted documents are held as they were read.
            Stage::SortDocs { input, .. } => input.yield_children(),
        }
    }

    /// Whether the plan sorts in memory: mongod's `hasSortStage`.
    fn sorts(&self) -> bool {
        match self {
            Stage::SortKeys { .. } | Stage::SortDocs { .. } => true,
            Stage::Point { .. } | Stage::Coll(_) | Stage::Ix(_) | Stage::Near(_) => false,
            Stage::Fetch { input, .. } | Stage::Skip { input, .. } => input.sorts(),
            Stage::Or { inputs, .. } => inputs.iter().any(Stage::sorts),
            Stage::Merge(merge) => merge.inputs.iter().any(Stage::sorts),
        }
    }
}

/// An index scan of `ix` from its start, when one streams.
fn index_scan(ix: &IxScan, opts: &Options) -> Result<Option<IndexScan>, StorageError> {
    let fields = ix.index.fields();
    let dirs: Vec<i32> = fields
        .iter()
        .map(|(_, d)| if *d < 0 { -1 } else { 1 })
        .collect();
    let collation = ix.index.collation.clone();
    let meta = Arc::new(IndexMeta {
        name: ix.index.name.clone(),
        key: ix.index.key.clone(),
        fields: fields.iter().map(|(f, _)| f.to_string()).collect(),
        dirs: dirs.clone(),
        collation: collation.clone(),
        sparse: ix.index.sparse,
        multikey: ix.index.is_multikey(),
    });
    // Each field's stored key for a value, as the entries hold it.
    let stored = |v: &Bson, dir: i32| -> Option<Vec<u8>> {
        sortkey::encode_value_directed(v, dir, collation.as_ref()).ok()
    };
    let join = |values: &[(Bson, i32)]| -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for (i, (v, dir)) in values.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(COMPOUND_SEP);
            }
            out.extend(stored(v, *dir)?);
        }
        Some(out)
    };
    let (limits, start, done) = if ix.no_bounds {
        // `min` / `max` name every field of the index, in its order.
        let bound = |d: Option<&Document>| -> Result<Option<Vec<u8>>, ()> {
            let Some(d) = d else { return Ok(None) };
            if d.keys()
                .map(String::as_str)
                .ne(meta.fields.iter().map(String::as_str))
            {
                return Err(());
            }
            let values: Vec<(Bson, i32)> = d.values().cloned().zip(dirs.iter().copied()).collect();
            join(&values).map(Some).ok_or(())
        };
        let (Ok(min), Ok(max)) = (bound(opts.min), bound(opts.max)) else {
            return Ok(None);
        };
        // Walking down from `max`, the store's seek starts past every entry
        // of that key; with no `max`, at the end of the index.
        let start_doc = if ix.backward { opts.max } else { opts.min };
        let start = match start_doc {
            None => Start::Edge,
            Some(d) => Start::Values(d.values().cloned().collect()),
        };
        (Limits::MinMax { min, max }, start, false)
    } else {
        let ranges: Vec<Ranges> = ix
            .bounds
            .iter()
            .zip(&dirs)
            .map(|(list, dir)| ranges(list, (*dir < 0) != ix.backward, collation.as_ref()))
            .collect();
        // The first entry the scan can need: each field's first interval
        // start in the scan's order (the low ends, or the high ends for a
        // field read against its direction), as the entries hold it.
        let mut firsts: Vec<(Bson, i32)> = Vec::with_capacity(dirs.len());
        for (list, dir) in ix.bounds.iter().zip(&dirs) {
            let reversed = (*dir < 0) != ix.backward;
            let pick = list
                .iter()
                .map(|iv| if reversed { &iv.hi } else { &iv.lo })
                .min_by_key(|v| super::exec::directed(v, reversed, collation.as_ref()));
            let Some(v) = pick else {
                firsts.clear();
                break;
            };
            firsts.push((v.clone(), *dir));
        }
        let done = ranges.iter().any(|list| list.is_empty()) || firsts.len() != dirs.len();
        let one_run = contiguous(&ix.bounds);
        let start = if done {
            Start::Edge
        } else {
            match join(&firsts) {
                Some(_) => Start::Values(firsts.iter().map(|(v, _)| v.clone()).collect()),
                None => return Ok(None),
            }
        };
        (
            Limits::Ranges {
                ranges,
                contiguous: one_run,
            },
            start,
            done,
        )
    };
    // `IndexBoundsChecker::getStartSeekPoint`. (A single run of keys passes
    // over what comes before it as it reads.)
    let seek = match &limits {
        Limits::Ranges {
            ranges,
            contiguous: false,
        } => Some(super::exec::start_point(ranges)),
        _ => None,
    };
    Ok(Some(IndexScan {
        meta,
        backward: ix.backward,
        limits,
        start,
        done,
        last: None,
        buf: VecDeque::new(),
        end: false,
        seen: HashSet::new(),
        distinct: None,
        run: None,
        seek,
        count_scan: false,
        sbe: false,
        ended: false,
        chunk: FIRST_CHUNK,
        read: None,
        t: Tally::default(),
    }))
}

/// The RecordIds of every entry a scan of `ix` reads from the store in its
/// first `works` units of work -- inside the bounds, sought past or
/// ending it -- and whether it came to its end within them: what a trial of
/// the plan over a large collection needs of it ([`super::order`]).
/// `width`: a DISTINCT_SCAN of that many leading fields. `None`: the index
/// does not stream.
pub(crate) fn scan_reach(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    ix: &IxScan,
    width: Option<usize>,
    works: i64,
) -> Result<Option<(Vec<RecordId>, bool)>, StorageError> {
    if !ix.index.plain {
        return Ok(None);
    }
    let Some(mut scan) = index_scan(ix, &Options::default())? else {
        return Ok(None);
    };
    scan.distinct = width;
    scan.read = Some(Vec::new());
    let vars = secantus_core::vars::Vars::new();
    let mut cx = Cx {
        storage,
        db,
        coll,
        vars: &vars,
        keys: 0,
        docs: 0,
        want: 0,
        write: false,
        pace: Pace::default(),
        indexes: &[],
        holding: false,
        paused: false,
    };
    let mut ended = false;
    for _ in 0..works {
        if matches!(scan.work(&mut cx)?, Step::End) {
            ended = true;
            break;
        }
    }
    Ok(Some((scan.read.take().unwrap_or_default(), ended)))
}

/// Whether an index scan can stream (see the module's doc).
///
/// Never a clustered collection's key: it has no index table, and reading
/// one that is not there finds no entries, which would pass for no matches
/// (RM-816: a `delete` of an `_id` range deleted nothing).
fn streams(ix: &IxScan) -> bool {
    ix.filter.is_none() && ix.index.plain && ix.index.clustered.is_none()
}

/// The stage `node` is, when it streams. `top`: the topmost FETCH, which
/// matches the command's own filter (`command`); the others match their own.
fn stage_of(
    node: &Node,
    command: Option<&Document>,
    opts: &Options,
    covered: bool,
) -> Result<Option<Stage>, StorageError> {
    let scan = |ix: &IxScan| -> Result<Option<Stage>, StorageError> {
        if !streams(ix) {
            return Ok(None);
        }
        Ok(index_scan(ix, opts)?.map(|s| Stage::Ix(Box::new(s))))
    };
    let stage = match node {
        Node::Express { index, value } => {
            let Some(field) = index.key.keys().next() else {
                return Ok(None);
            };
            Some(Stage::Point {
                filter: doc! { field.clone(): { "$eq": value.clone() } },
                done: false,
                keyed: index.clustered.is_none(),
                t: Tally::default(),
            })
        }
        Node::IdHack(value) => Some(Stage::Point {
            filter: doc! { "_id": { "$eq": value.clone() } },
            done: false,
            keyed: true,
            t: Tally::default(),
        }),
        // A scan between two `_id`s seeks the clustered table (RM-819).
        Node::CollScan {
            range: Some(range),
            backward,
            filter,
            ..
        } => {
            // The scan's own filter: mongod does not recheck an `_id`
            // comparison its bounds decided, so NaN is ordered there and
            // the string range takes its far end (RM-948).
            let mut scan = CollScan::new(*backward, filter.as_deref().cloned(), false);
            scan.range = Some(range.clone());
            Some(Stage::Coll(scan))
        }
        Node::CollScan {
            backward, oplog, ..
        } => {
            let mut scan = CollScan::new(*backward, command.cloned(), false);
            scan.oplog = *oplog;
            Some(Stage::Coll(scan))
        }
        Node::Fetch { filter, input } => {
            let Some(input) = stage_of(input, None, opts, false)? else {
                return Ok(None);
            };
            let filter = match command {
                Some(c) => Some(c.clone()),
                None => filter.as_deref().cloned(),
            };
            Some(Stage::Fetch {
                filter: filter.map(Matcher::from),
                input: Box::new(input),
                counted: true,
                ahead: None,
                fit: CHUNK,
                t: Tally::default(),
            })
        }
        // mongod skips index entries below the FETCH when nothing is
        // filtered after it: the skipped keys are examined, their
        // documents never read (`FETCH <- SKIP <- IXSCAN`).
        Node::Skip(n, input) if command.is_none() => {
            let Some(input) = stage_of(input, None, opts, false)? else {
                return Ok(None);
            };
            Some(Stage::Skip {
                left: *n,
                input: Box::new(input),
                t: Tally::default(),
            })
        }
        Node::IxScan(ix) => {
            let Some(s) = scan(ix)? else { return Ok(None) };
            // A scan at the top of the plan (covered, or a RETURN_KEY's)
            // answers from the keys and examines no document. This store's
            // keys are not the values they stand for, so each document is
            // read to answer, and not counted.
            if command.is_some() || covered {
                Some(Stage::Fetch {
                    filter: None,
                    input: Box::new(s),
                    counted: false,
                    ahead: None,
                    fit: CHUNK,
                    t: Tally::default(),
                })
            } else {
                Some(s)
            }
        }
        // The first document of each key a `$group` answers from
        // (`$groupByDistinctScan`), covered or fetched.
        Node::DistinctScan(ix, width, _) => {
            if !streams(ix) {
                return Ok(None);
            }
            let Some(mut s) = index_scan(ix, opts)? else {
                return Ok(None);
            };
            s.distinct = Some(*width);
            Some(Stage::Fetch {
                filter: None,
                input: Box::new(Stage::Ix(Box::new(s))),
                counted: !covered,
                ahead: None,
                fit: CHUNK,
                t: Tally::default(),
            })
        }
        Node::Or(inputs) => {
            let mut stages = Vec::with_capacity(inputs.len());
            for input in inputs {
                let Some(s) = stage_of(input, None, opts, false)? else {
                    return Ok(None);
                };
                stages.push(s);
            }
            Some(Stage::Or {
                inputs: stages,
                pos: 0,
                seen: HashSet::new(),
                t: Tally::default(),
            })
        }
        Node::Sort {
            pattern,
            limit,
            on_keys: true,
            input,
            ..
        } => {
            let pattern: Vec<(String, bool)> = pattern
                .iter()
                .map(|(k, v)| (k.clone(), crate::util::as_i64(v).unwrap_or(1) < 0))
                .collect();
            // Each scan below holds every sort field: the keys sort.
            fn holds(node: &Node, pattern: &[(String, bool)]) -> bool {
                match node {
                    Node::IxScan(ix) => pattern.iter().all(|(f, _)| ix.index.position(f).is_some()),
                    Node::Or(inputs) => inputs.iter().all(|i| holds(i, pattern)),
                    _ => false,
                }
            }
            // A covered projection below the sort: the keys it projects sort.
            let mut input = input.as_ref();
            let mut covered = None;
            while let Node::Projection {
                name,
                spec,
                input: below,
            } = input
            {
                if *name == "PROJECTION_COVERED" {
                    covered = Some(spec.clone());
                }
                input = below;
            }
            if !holds(input, &pattern) {
                return Ok(None);
            }
            let Some(input) = stage_of(input, None, opts, false)? else {
                return Ok(None);
            };
            Some(Stage::SortKeys {
                pattern,
                limit: *limit,
                input: Box::new(input),
                sorted: None,
                collation: opts.collation.cloned(),
                budget: opts.sort_budget,
                covered,
                t: Tally::default(),
                report: None,
            })
        }
        Node::SortMerge {
            pattern,
            dedup,
            inputs,
        } => {
            let pattern: Vec<(String, bool)> = pattern
                .iter()
                .map(|(k, v)| (k.clone(), crate::util::as_i64(v).unwrap_or(1) < 0))
                .collect();
            let mut stages = Vec::with_capacity(inputs.len());
            for input in inputs {
                // Each child is an index scan holding every sort field (a
                // FETCH above one that filters), so its heads are compared
                // by their keys, as mongod's are.
                let ix = match input {
                    Node::IxScan(ix) => ix,
                    Node::Fetch { input: inner, .. } => match inner.as_ref() {
                        Node::IxScan(ix) => ix,
                        _ => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                if !pattern.iter().all(|(f, _)| ix.index.position(f).is_some()) {
                    return Ok(None);
                }
                let Some(s) = stage_of(input, None, opts, false)? else {
                    return Ok(None);
                };
                stages.push(s);
            }
            Some(Stage::Merge(Box::new(Merge {
                pattern,
                inputs: stages,
                queue: None,
                heads: Heap::new(),
                seen: HashSet::new(),
                dedup: *dedup,
                t: Tally::default(),
            })))
        }
        _ => None,
    };
    Ok(stage)
}

/// The statement ran out of time at a batched delete's yield point.
pub(crate) fn out_of_time() -> StorageError {
    use secantus_core::deadline::MaxTimeMsExpired as E;
    StorageError::WriteError {
        code: E::CODE,
        errmsg: E::MESSAGE.to_string(),
        exec: false,
    }
}

/// A read in progress: the plan and where it stands.
pub(crate) struct Stream {
    db: String,
    coll: String,
    root: Stage,
    vars: Vars,
    /// Results still to skip, and still to return.
    skip: i64,
    limit: Option<i64>,
    /// Results read for a batch that did not fit in it: the next batch's
    /// first (mongod stashes them the same way).
    stashed: VecDeque<Found>,
    done: bool,
    keys: i64,
    docs: i64,
    /// The key each result was found at is asked for.
    want_keys: bool,
    /// A COUNT_SCAN: results are index entries, counted without their
    /// documents.
    keys_only: bool,
    /// What the run's stages at the top did, which the stream does for them
    /// (RM-359): `skip` at its start, the LIMIT reached, and the work that
    /// found it so; the yields between batches.
    skip_given: i64,
    limit_reached: bool,
    limit_eof_work: bool,
    /// No batch has been read yet: `find`'s, whose executor works its
    /// LIMIT once more after the last result, where a `getMore`'s asks
    /// whether the plan is at its end first (measured 8.2.11).
    first: bool,
    /// The read below a write's UPDATE or DELETE ([`Stream::for_write`]),
    /// which is never `find`'s first batch.
    write: bool,
    /// How that read yields, kept between its batches, the indexes its plan
    /// reads, and whether the write stages its documents (a batched delete)
    /// rather than writing each as it is read.
    pace: Pace,
    indexes: Vec<String>,
    staged: bool,
    /// The batch being read holds documents its write takes before the next
    /// yield, and stopped for that ([`Cx::yielded`]).
    holding: bool,
    paused: bool,
    /// The read stages a batched delete's documents (RM-501): its executor
    /// may yield before each `work()` call that returns one, as mongod's
    /// does ([`Stream::pull_for_write`]).
    boundaries: bool,
    yields: Yields,
    /// The yields the last batch's profile entry reports.
    shown: Yields,
    /// A write's read ([`Stream::pull_for_write`]): the error that ended it
    /// part-way, kept apart so the results matched before it are returned.
    failed: Option<Option<StorageError>>,
    /// The keys and documents a trial examined before the first batch
    /// ([`Stream::buffer_trial`]), which that batch counts.
    carried: (i64, i64),
    /// The trial's winner ran out, and has not been worked since: `find`'s
    /// first batch, past what the trial buffered, works it once more and
    /// finds it at its end (measured 8.2.11: the FETCH over an IXSCAN works
    /// once more than the scan).
    ran_out: bool,
    /// A batched delete's read ([`Stream::works_to_end`]).
    drains: bool,
    /// The plan is the plan cache's, run under mongod's CACHED_PLAN
    /// ([`Stream::buffer_trial`]).
    cached: Option<CachedRun>,
    /// The plan the read runs, whose root's works are the executor's
    /// `work()` calls, and how many of them were pinged to the yield
    /// policy ([`Stream::ping_works`], `internalQueryExecYieldIterations`).
    plan: Option<Node>,
    pinged: i64,
    /// The read is a pipeline's front that mongod runs in its slot-based
    /// engine, whose stages ping the yield policy where they are called
    /// rather than at a plan's root ([`Stream::pings_as_sbe`]).
    sbe_pings: bool,
    /// The read is a `find` cursor mongod runs in SBE (a query setting's
    /// `queryFramework: "sbe"`, RM-355): its executor's tracker goes on
    /// between its batches ([`Stream::ping_works`]), and its `LIMIT` is at
    /// its end only for the call that finds it so, not for the result that
    /// reaches it, so a batch the limit fills exactly leaves the cursor
    /// open.
    sbe_find: bool,
    /// The pings the SBE executor's tracker has counted since it last said
    /// yes, kept between batches.
    tracker: i32,
    /// The last batch ended on the result that reached the limit, with the
    /// cursor still open for the call that finds it at its end.
    limit_open: bool,
    /// The read is a `$lookup` sub-pipeline's query, whose executor is its
    /// own (a tracker of its own) and runs the plan under the plan cache
    /// (`setForcePlanCache`): the results the trial period buffers before the
    /// executor's first `getNext` it ends, `numResults` of them at most
    /// ([`Stream::as_trial_executor`]).
    trial_results: Option<i64>,
    /// The trial period's `numResults` is the query's own limit (it is at
    /// most the 101 of `getTrialPeriodNumToReturn`), so a plan that returns
    /// that many results is stopped by its limit, not by the trial.
    trial_limited: bool,
    /// The results this read has handed out, and the plan root's works when
    /// it handed out the `numResults`-th: where the trial period ended when
    /// it stopped short of the plan's end ([`Stream::ping_works`]).
    produced: i64,
    trial_marks: Vec<(i64, i64)>,
    /// No `$limit` is pushed down into the query, so the cursor stage loads
    /// its results in buffers of 32, then twice as many each time.
    trial_loads: bool,
    /// The results the cursor had taken when it let go of the executor
    /// ([`Stream::abandoned_after_taking`]).
    abandoned_at: Option<i64>,
    /// The trial's results were read when the executor was made, and held
    /// ([`Stream::read_ahead_trial`]).
    read_ahead: bool,
    /// How many of the trial and the loads were pinged by earlier batches.
    parts_pinged: usize,
    /// A read came back short of what it was asked for, or empty, with the
    /// plan at its end.
    end_found: bool,
}

/// The results the cursor stage of a sub-pipeline's query loads first.
const FIRST_LOAD: i64 = 32;

/// The calls a slot-based plan made to the yield policy (`PlanStage::
/// checkForInterruptAndYield`, which `ScanStage`, `IndexScanStageBase`, a
/// sort's output and a hash aggregation make at the top of each `getNext`),
/// read off the stages the classic plan ran, as they are in the slot-based
/// engine (RM-355, `plan_executor_sbe.cpp`'s executor pings none of its own):
///
/// - a collection scan: one for each document it reads, and one more for the
///   call that finds its end;
/// - an index scan: one for each key it returns and one for its end, and each
///   fetch under it a `ScanStage` seeking one record, which the loop join
///   gives a `LimitSkipStage` of one: one call for each key;
/// - a sort: one for each document it returns and one at its end, after its
///   input's whole (the sort drains it when it opens);
/// - a limit calls its input no more once it has returned its limit
///   (`LimitSkipStage::getNext`), so finds no end of it then.
///
/// `eof`: the root has found its end; `started`: the root has been worked.
/// `None` for a plan of other stages.
fn sbe_works(node: &Node, stats: &Stats, eof: bool, started: bool) -> Option<i64> {
    match node {
        Node::CollScan {
            oplog: None,
            range: None,
            ..
        } => Some(stats.docs + i64::from(eof)),
        Node::IxScan(scan) => ix_scan_works(scan, stats).map(|n| n + i64::from(eof)),
        Node::Fetch { input, .. } => {
            let Node::IxScan(scan) = input.as_ref() else {
                return None;
            };
            let child = stats.children.first()?;
            let returned = ix_scan_works(scan, child)?;
            Some(2 * returned + i64::from(eof))
        }
        // The count scan SBE's `ixseek` makes of it reads keys alike.
        Node::CountScan(scan) => ix_scan_works(scan, stats).map(|n| n + i64::from(eof)),
        Node::Projection { input, .. } | Node::Skip(_, input) => {
            sbe_works(input, stats.children.first()?, eof, started)
        }
        // A limit that was reached is at its end without calling its input
        // again: the input is not found at its end by it.
        Node::Limit(limit, input) => sbe_works(
            input,
            stats.children.first()?,
            eof && stats.n_returned < *limit,
            started,
        ),
        Node::Sort { input, .. } => {
            let below = sbe_works(input, stats.children.first()?, started, started)?;
            Some(below + stats.n_returned + i64::from(eof))
        }
        _ => None,
    }
}

/// The keys a plain index scan returns, which each cost one call. An index
/// scan with a filter on its keys, a multikey index or one that is not plain
/// is not modelled.
fn ix_scan_works(scan: &IxScan, stats: &Stats) -> Option<i64> {
    let plain = scan.index.plain
        && scan.filter.is_none()
        && scan.index.multikey_paths.iter().all(Vec::is_empty)
        && one_interval(&scan.bounds);
    plain.then_some(stats.n_returned)
}

/// The bounds are one interval of keys, as one seek reads them (SBE's
/// `generateSingleIntervalIndexScan`): points on the leading fields, a range
/// on the next, the whole of what is left. Several intervals take another
/// shape of plan, which pings elsewhere.
fn one_interval(bounds: &[Vec<super::bounds::Interval>]) -> bool {
    let mut ranged = false;
    for field in bounds {
        let [interval] = field.as_slice() else {
            return false;
        };
        if ranged {
            if !interval.is_all() {
                return false;
            }
        } else if !interval.is_point() {
            ranged = true;
            if interval.is_all() {
                continue;
            }
        }
    }
    true
}

/// mongod's CACHED_PLAN over the plan its plan cache held (RM-458): it
/// hands out its trial's results one per work before it works the plan
/// again, and passes on every work after (`CachedPlanStage::doWork`).
#[derive(Clone, Copy, Debug, Default)]
struct CachedRun {
    /// The trial's results past the plan's skip, and those still to hand out.
    results: i64,
    left: i64,
    /// The plan's works and needTime when its trial stopped.
    works: i64,
    need_time: i64,
    /// The result at the front of the stash was handed out already: the
    /// executor holds it for the next batch, which it did not fit.
    held: bool,
    /// `find`'s executor worked the stage once more with the plan at its
    /// end, which the stage answers without working the plan.
    eof_work: bool,
}

/// The yields a run went through: a cursor's between its batches, a
/// write's around each document it writes.
#[derive(Clone, Copy, Default)]
pub(crate) struct Yields {
    pub saved: i64,
    pub restored: i64,
}

impl Stream {
    /// A read of `plan` over `db.coll`, when it is one that streams. Each
    /// document is matched against the command's own `filter` at the
    /// topmost FETCH (or the scan of the collection), not the plan's
    /// residual filter there: the plan's is a rewrite for `explain`, and the
    /// command's is what a `find` answers and validates (an index's bounds
    /// only narrow which documents are fetched, so the counts are the same).
    /// A FETCH below an OR keeps its own filter, which decides what the OR
    /// passes on and so remembers.
    ///
    /// A filter with an `$expr`, which can fail on a document, is run in the
    /// plan's order instead ([`in_plan_order`]): which documents the `$expr`
    /// is run on decides whether the command fails (RM-936).
    pub(crate) fn of_plan(
        plan: &Node,
        db: &str,
        coll: &str,
        filter: &Document,
        vars: &Vars,
    ) -> Result<Option<Stream>, StorageError> {
        Stream::of_plan_with(plan, db, coll, filter, vars, &Options::default())
    }

    /// [`Self::of_plan`], with what the read asks beyond the plan.
    pub(crate) fn of_plan_with(
        plan: &Node,
        db: &str,
        coll: &str,
        filter: &Document,
        vars: &Vars,
        opts: &Options,
    ) -> Result<Option<Stream>, StorageError> {
        // A LIMIT over a SKIP, and the projection at any level of them (a
        // covered plan's is below its LIMIT): the caller projects each batch.
        let mut node = plan;
        let mut covered = false;
        let (mut limit, mut skip) = (None, 0);
        loop {
            match node {
                Node::Projection { name, input, .. } => {
                    covered = *name == "PROJECTION_COVERED";
                    node = input;
                }
                Node::ReturnKey(input) | Node::SortKeyGenerator(input) | Node::Subplan(input) => {
                    node = input
                }
                Node::Limit(n, input) if limit.is_none() && skip == 0 => {
                    limit = Some(*n);
                    node = input;
                }
                Node::Skip(n, input) if skip == 0 => {
                    skip = *n;
                    node = input;
                }
                _ => break,
            }
        }
        let command = (!filter.is_empty()).then(|| filter.clone());
        // A blocking sort of documents at the top sorts what the plan below
        // it returns, whose topmost FETCH matches the command's filter.
        // A sort over what is no index scan sorts whole documents, whatever
        // type mongod prints for it (a `findAndModify`'s SORT over a
        // COLLSCAN is `default`).
        // A covered projection between them projects the keys (mongod
        // 8.2.11's `SORT <- PROJECTION_COVERED <- IXSCAN`).
        fn of_keys(n: &Node) -> bool {
            match n {
                Node::IxScan(_) => true,
                Node::Or(inputs) => inputs.iter().all(|i| matches!(i, Node::IxScan(_))),
                Node::Projection { input, .. } => of_keys(input),
                _ => false,
            }
        }
        if let Node::Sort {
            pattern,
            limit: sort_limit,
            on_keys,
            keeps_metadata,
            input,
        } = node
        {
            if *on_keys && of_keys(input) {
                // A sort of index keys below the FETCH: `stage_of`'s.
            } else {
                let Some(mut below) = Stream::of_plan_with(input, db, coll, filter, vars, opts)?
                else {
                    return Ok(None);
                };
                let inner = std::mem::replace(
                    &mut below.root,
                    Stage::Coll(CollScan::new(false, None, true)),
                );
                below.root = Stage::SortDocs {
                    pattern: pattern.clone(),
                    limit: *sort_limit,
                    input: Box::new(inner),
                    sorted: None,
                    collation: opts.collation.cloned(),
                    budget: opts.sort_budget,
                    project: match input.as_ref() {
                        Node::Projection { spec, .. } => {
                            Some(Box::new((spec.clone(), command.clone())))
                        }
                        _ => None,
                    },
                    keeps_metadata: *keeps_metadata,
                    rows_for: opts.sort_rows_for.map(<[Bson]>::to_vec),
                    t: Tally::default(),
                    report: None,
                    kept: opts.keep_sort_input.then(Vec::new),
                    taken: Vec::new(),
                    outside: (!opts.keys).then(Outside::default),
                };
                below.skip = skip;
                below.skip_given = skip;
                below.limit = limit;
                below.plan = Some(plan.clone());
                return Ok(Some(below));
            }
        }
        // The topmost FETCH (or the collection scan) matches the command's
        // filter; a bare scan at the top is wrapped in a reading FETCH.
        let top = match node {
            Node::Fetch { filter: own, .. } if runs_expr(filter) => {
                Some(in_plan_order(own.as_deref(), filter))
            }
            Node::CollScan { filter: own, .. } if runs_expr(filter) => {
                Some(own.as_deref().cloned().unwrap_or_default())
            }
            Node::Fetch { .. } | Node::CollScan { .. } => Some(command.clone().unwrap_or_default()),
            _ => None,
        };
        let root = match top {
            Some(f) => stage_of(node, Some(&f), opts, covered)?,
            None => stage_of(node, None, opts, covered).map(|s| {
                s.map(|s| match s {
                    already @ Stage::Fetch { .. } => already,
                    other => Stage::Fetch {
                        filter: None,
                        input: Box::new(other),
                        counted: false,
                        ahead: None,
                        fit: CHUNK,
                        t: Tally::default(),
                    },
                })
            })?,
        };
        let Some(mut root) = root else {
            return Ok(None);
        };
        if let Stage::Fetch { input, ahead, .. } = &mut root {
            if matches!(input.as_ref(), Stage::Ix(_)) {
                *ahead = Some(VecDeque::new());
            }
        }
        // An empty filter matches every document: nothing to run.
        if command.is_none() {
            clear_top_filter(&mut root);
        }
        Ok(Some(Stream {
            db: db.to_string(),
            coll: coll.to_string(),
            root,
            vars: vars.clone(),
            skip,
            limit,
            stashed: VecDeque::new(),
            done: false,
            keys: 0,
            docs: 0,
            want_keys: opts.keys,
            keys_only: false,
            skip_given: skip,
            limit_reached: false,
            limit_eof_work: false,
            first: true,
            write: false,
            pace: Pace::default(),
            indexes: Vec::new(),
            staged: false,
            holding: false,
            paused: false,
            boundaries: false,
            yields: Yields::default(),
            shown: Yields::default(),
            failed: None,
            carried: (0, 0),
            ran_out: false,
            drains: false,
            cached: None,
            plan: Some(plan.clone()),
            pinged: 0,
            trial_results: None,
            trial_limited: false,
            produced: 0,
            trial_marks: Vec::new(),
            read_ahead: false,
            parts_pinged: 0,
            end_found: false,
            trial_loads: false,
            abandoned_at: None,
            sbe_pings: false,
            sbe_find: false,
            tracker: 0,
            limit_open: false,
        }))
    }

    /// A `$near`'s read over `db.coll`: the ring search `measure` makes,
    /// bounded on the index's other fields by `base`, each document it
    /// returns matched against `filter`, after `skip`, up to `limit` (0: no
    /// limit).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn of_near(
        db: &str,
        coll: &str,
        filter: &Document,
        vars: &Vars,
        measure: Measure,
        base: Vec<FieldBounds>,
        skip: i64,
        limit: i64,
    ) -> Stream {
        let root = Stage::Near(Box::new(NearStage {
            search: measure.search(base),
            measure,
            filter: (!filter.is_empty()).then(|| filter.clone().into()),
            held: None,
            t: Tally::default(),
        }));
        Stream {
            db: db.to_string(),
            coll: coll.to_string(),
            root,
            vars: vars.clone(),
            skip: skip.max(0),
            limit: (limit > 0).then_some(limit),
            stashed: VecDeque::new(),
            done: false,
            keys: 0,
            docs: 0,
            want_keys: false,
            keys_only: false,
            skip_given: skip.max(0),
            limit_reached: false,
            limit_eof_work: false,
            first: true,
            write: false,
            pace: Pace::default(),
            indexes: Vec::new(),
            staged: false,
            holding: false,
            paused: false,
            boundaries: false,
            yields: Yields::default(),
            shown: Yields::default(),
            failed: None,
            carried: (0, 0),
            ran_out: false,
            drains: false,
            cached: None,
            plan: None,
            pinged: 0,
            trial_results: None,
            trial_limited: false,
            produced: 0,
            trial_marks: Vec::new(),
            read_ahead: false,
            parts_pinged: 0,
            end_found: false,
            trial_loads: false,
            abandoned_at: None,
            sbe_pings: false,
            sbe_find: false,
            tracker: 0,
            limit_open: false,
        }
    }

    /// The read of a `count`'s plan below its COUNT stage (`input`), when it
    /// streams: a COUNT_SCAN reads index entries alone, anything else as a
    /// `find` of the same plan reads.
    pub(crate) fn of_count(
        input: &Node,
        db: &str,
        coll: &str,
        filter: &Document,
        vars: &Vars,
        opts: &Options,
    ) -> Result<Option<Stream>, StorageError> {
        let Node::CountScan(ix) = input else {
            return Stream::of_plan_with(input, db, coll, filter, vars, opts);
        };
        if !streams(ix) {
            return Ok(None);
        }
        let Some(mut scan) = index_scan(ix, opts)? else {
            return Ok(None);
        };
        scan.count_scan = true;
        Ok(Some(Stream {
            db: db.to_string(),
            coll: coll.to_string(),
            root: Stage::Ix(Box::new(scan)),
            vars: vars.clone(),
            skip: 0,
            limit: None,
            stashed: VecDeque::new(),
            done: false,
            keys: 0,
            docs: 0,
            want_keys: false,
            keys_only: true,
            skip_given: 0,
            limit_reached: false,
            limit_eof_work: false,
            first: true,
            write: false,
            pace: Pace::default(),
            indexes: Vec::new(),
            staged: false,
            holding: false,
            paused: false,
            boundaries: false,
            yields: Yields::default(),
            shown: Yields::default(),
            failed: None,
            carried: (0, 0),
            ran_out: false,
            drains: false,
            cached: None,
            plan: Some(input.clone()),
            pinged: 0,
            trial_results: None,
            trial_limited: false,
            produced: 0,
            trial_marks: Vec::new(),
            read_ahead: false,
            parts_pinged: 0,
            end_found: false,
            trial_loads: false,
            abandoned_at: None,
            sbe_pings: false,
            sbe_find: false,
            tracker: 0,
            limit_open: false,
        }))
    }

    /// Run a `count` over the read: how many results there are after
    /// `skip`, up to `limit` (0: no limit), and what reading them examined.
    /// mongod's COUNT stops reading at its limit.
    pub(crate) fn count(
        &mut self,
        storage: &dyn Storage,
        skip: i64,
        limit: i64,
    ) -> Result<(i64, i64, i64), StorageError> {
        self.skip = skip.max(0);
        self.skip_given = self.skip;
        self.limit = (limit > 0).then_some(limit);
        let (mut n, mut keys, mut docs) = (0i64, 0i64, 0i64);
        loop {
            let batch = self.batch(storage, CHUNK, usize::MAX, false, None)?;
            n += batch.docs.len() as i64;
            keys += batch.keys_examined;
            docs += batch.docs_examined;
            if batch.exhausted {
                return Ok((n, keys, docs));
            }
        }
    }

    /// Every result of the read, with each one's RecordId, and what reading
    /// them examined: a read made whole, as a write's or a `distinct`'s is.
    /// What the plan's blocking sort of documents took in, in the order it
    /// took it, once it has run, when [`Options::keep_sort_input`] asked.
    pub(crate) fn sort_counts(&self) -> Option<secantus_core::memlimit::SpillReport> {
        match &self.root {
            Stage::SortDocs { report, .. } => report.as_deref().cloned(),
            _ => None,
        }
    }

    pub(crate) fn take_sort_input(&mut self) -> Option<Vec<Vec<u8>>> {
        match &mut self.root {
            Stage::SortDocs { kept, .. } => kept.take(),
            _ => None,
        }
    }

    /// A count scan run as SBE's `ixseek` runs it, for a pipeline's group
    /// (RM-494): it counts the keys within its bounds and not the call that
    /// finds its end, which classic `CountScan::doWork` counts (measured
    /// 8.2.11: `{x: {$lte: 5}}` over keys 0 to 11 examines 6, `{x: 99}` 0).
    ///
    /// `seeks`: the plan seeks each interval on its own. Its other form, an
    /// `ixscan_generic`, reads key after key and examines the key outside
    /// the bounds that sends it seeking, as the classic scan does.
    pub(crate) fn count_as_sbe(&mut self, seeks: bool) {
        if let Stage::Ix(scan) = &mut self.root {
            scan.count_scan = false;
            scan.sbe = seeks;
        }
    }

    /// The read's index scan is run as SBE's `ixseek` runs it
    /// ([`IndexScan::sbe`]).
    pub(crate) fn seeks_as_sbe(&mut self) {
        let mut stage = &mut self.root;
        loop {
            stage = match stage {
                Stage::Ix(scan) => {
                    scan.sbe = true;
                    return;
                }
                Stage::Fetch { input, .. } | Stage::Skip { input, .. } => input,
                _ => return,
            };
        }
    }

    /// Read no further than `limit` results.
    pub(crate) fn stop_after(&mut self, limit: i64) {
        self.limit = Some(limit);
    }

    pub(crate) fn read_all(&mut self, storage: &dyn Storage) -> Result<ReadAll, StorageError> {
        let mut out = ReadAll::default();
        loop {
            let batch = self.batch(storage, CHUNK, usize::MAX, false, None)?;
            out.keys_examined += batch.keys_examined;
            out.docs_examined += batch.docs_examined;
            out.rids.extend(batch.rids);
            out.docs.extend(batch.docs);
            out.keys.extend(batch.keys);
            if batch.exhausted {
                return Ok(out);
            }
        }
    }

    /// [`Self::read_all`], handing over what each batch of no more than
    /// [`LARGE`] bytes holds, until `take` wants no more: the keys and the
    /// documents examined.
    pub(crate) fn read_through(
        &mut self,
        storage: &dyn Storage,
        mut take: impl FnMut(Batch) -> Result<bool, StorageError>,
    ) -> Result<(i64, i64), StorageError> {
        let (mut keys, mut docs) = (0, 0);
        loop {
            let batch = self.batch(storage, CHUNK, LARGE, false, None)?;
            keys += batch.keys_examined;
            docs += batch.docs_examined;
            let exhausted = batch.exhausted;
            if !take(batch)? || exhausted {
                return Ok((keys, docs));
            }
        }
    }

    /// [`Self::read_all`], stopping past [`LARGE`] bytes: what it read, and
    /// whether that is all of it.
    pub(crate) fn read_held(
        &mut self,
        storage: &dyn Storage,
    ) -> Result<(ReadAll, bool), StorageError> {
        let (mut out, mut bytes) = (ReadAll::default(), 0);
        loop {
            let batch = self.batch(storage, CHUNK, LARGE, false, None)?;
            out.keys_examined += batch.keys_examined;
            out.docs_examined += batch.docs_examined;
            bytes += batch.docs.iter().map(Vec::len).sum::<usize>();
            if self.keys_only {
                // Each stands for a document.
                bytes += batch.docs.len() * (EMPTY.len() + std::mem::size_of::<Vec<u8>>());
            }
            out.rids.extend(batch.rids);
            out.docs.extend(batch.docs);
            out.keys.extend(batch.keys);
            if batch.exhausted || bytes >= LARGE {
                return Ok((out, batch.exhausted));
            }
        }
    }

    /// The projection below the blocking sort at the top of the plan.
    pub(crate) fn projected_below_sort(&self) -> Option<Projected> {
        match &self.root {
            Stage::SortDocs { project, .. } => project.clone(),
            _ => None,
        }
    }

    /// Whether the plan's blocking sort of documents at the top takes in more
    /// than [`LARGE`] bytes. The stream then reads what the sort takes in,
    /// from the start and in the plan's order, for the caller to sort.
    pub(crate) fn outgrows_sort(&mut self, storage: &dyn Storage) -> Result<bool, StorageError> {
        let Stage::SortDocs {
            sorted: None,
            input,
            taken,
            ..
        } = &mut self.root
        else {
            return Ok(false);
        };
        // A trial's results are the sort's already.
        if self.done || !self.stashed.is_empty() {
            return Ok(false);
        }
        let (keys, docs) = std::mem::take(&mut self.carried);
        let mut cx = Cx {
            storage,
            db: &self.db,
            coll: &self.coll,
            vars: &self.vars,
            keys,
            docs,
            want: 0,
            write: self.write,
            pace: std::mem::take(&mut self.pace),
            indexes: &self.indexes,
            holding: false,
            paused: false,
        };
        let mut bytes = 0;
        while bytes < LARGE {
            let Some(m) = next_read(input, &mut cx)? else {
                break;
            };
            bytes += m.doc.as_ref().map_or(0, Vec::len);
            taken.push(m);
        }
        self.carried = (cx.keys, cx.docs);
        self.pace = cx.pace;
        if bytes < LARGE {
            return Ok(false);
        }
        self.stashed = std::mem::take(taken)
            .into_iter()
            .filter_map(|m| {
                Some(Found {
                    doc: m.doc?,
                    rid: m.rid,
                    entry: m.entry,
                    yields: secantus_core::deadline::yields(),
                    from_keys: m.from_keys,
                })
            })
            .collect();
        let input = std::mem::replace(
            input,
            Box::new(Stage::Coll(CollScan::new(false, None, true))),
        );
        self.root = *input;
        (self.skip, self.skip_given, self.limit) = (0, 0, None);
        // What is left is not the plan `explain` gives, whose works are not
        // counted any further.
        self.plan = None;
        self.cached = None;
        Ok(true)
    }

    /// The plan reads one index scan (or none): mongod gives a document's
    /// `{$meta: "indexKey"}` only then (measured 8.2.11).
    pub(crate) fn single_scan(&self) -> bool {
        fn scans(stage: &Stage) -> usize {
            match stage {
                Stage::Coll(_) => 0,
                Stage::Ix(_) | Stage::Point { .. } | Stage::Near(_) => 1,
                Stage::Fetch { input, .. } | Stage::Skip { input, .. } => scans(input),
                Stage::Or { inputs, .. } => inputs.iter().map(scans).sum(),
                Stage::Merge(merge) => merge.inputs.iter().map(scans).sum(),
                Stage::SortKeys { input, .. } | Stage::SortDocs { input, .. } => scans(input),
            }
        }
        scans(&self.root) <= 1
    }

    /// Whether the plan sorts in memory: mongod's `hasSortStage`, which a
    /// cursor's every batch reports.
    pub(crate) fn has_sort_stage(&self) -> bool {
        self.root.sorts()
    }

    /// What a document counts for in a byte budget beyond its BSON: a
    /// batched delete's is the working set member it is staged in.
    fn held_bytes(&self) -> usize {
        if self.boundaries {
            crate::storage::STAGED_DOC_OVERHEAD_BYTES
        } else {
            0
        }
    }

    /// Up to `want` results that pass the filter (`want` 0: no count
    /// limit), and none past the one that brings them to `budget` bytes,
    /// read on from where the last batch stopped.
    fn read(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        budget: Option<usize>,
    ) -> Result<Vec<Found>, StorageError> {
        let held = self.held_bytes();
        let mut cx = Cx {
            storage,
            db: &self.db,
            coll: &self.coll,
            vars: &self.vars,
            keys: self.keys,
            docs: self.docs,
            want: 0,
            write: self.write,
            pace: std::mem::take(&mut self.pace),
            indexes: &self.indexes,
            holding: self.holding,
            paused: false,
        };
        let mut out = Vec::new();
        let mut bytes = 0usize;
        // A write's statement pings as it changes each document.
        let live = !self.write
            && !self.sbe_pings
            && !self.sbe_find
            && self.trial_results.is_none()
            && secantus_core::deadline::yield_iterations() >= 0
            && self
                .plan
                .as_ref()
                .is_some_and(|p| !matches!(p, Node::Express { .. } | Node::IdHack(_)));
        let result = (|| {
            while !((want > 0 && out.len() >= want) || budget.is_some_and(|b| bytes >= b)) {
                // A `getMore`'s executor asks whether the plan is at its
                // end before it works it (a SORT_MERGE knows it is).
                if !self.first && self.root.is_eof() {
                    self.done = true;
                    break;
                }
                cx.want = if want > 0 { want - out.len() } else { 0 };
                // The executor's yield point before the work that finds the
                // next document, or the end.
                if cx.yielded()? {
                    if let Some(keys) = self.root.yield_now() {
                        cx.keys = keys;
                    }
                }
                // mongod pings before the work, not after it.
                if live {
                    self.pinged += 1;
                    secantus_core::deadline::work_units(1).map_err(|_| out_of_time())?;
                }
                let Some(m) = self.root.next(&mut cx)? else {
                    self.done = true;
                    break;
                };
                let doc = match m.doc {
                    Some(doc) => doc,
                    // A COUNT_SCAN's result is its entry.
                    None if self.keys_only => Vec::new(),
                    None => continue,
                };
                bytes += doc.len() + held;
                cx.holding = self.boundaries && !self.staged;
                // mongod's executor pings its yield policy at each work, as
                // the read goes: a running operation's `numYields` counts
                // live (measured 8.2.11, RM-216). The works the root made
                // for this document are pinged now, and the batch's end
                // pings only those after them.
                if live {
                    let works = self.root.tally().own;
                    if works > self.pinged {
                        let new = works - self.pinged;
                        self.pinged = works;
                        secantus_core::deadline::work_units(new).map_err(|_| out_of_time())?;
                    }
                }
                out.push(Found {
                    doc,
                    rid: m.rid,
                    entry: m.entry,
                    yields: secantus_core::deadline::yields(),
                    from_keys: m.from_keys,
                });
            }
            Ok(())
        })();
        self.keys = cx.keys;
        self.docs = cx.docs;
        self.pace = cx.pace;
        self.paused = cx.paused;
        if cx.paused {
            return Ok(out);
        }
        match (result, &mut self.failed) {
            // A write's read ends at the error with what it matched before.
            (Err(e), Some(failed)) => {
                *failed = Some(e);
                self.done = true;
                Ok(out)
            }
            (result, _) => result.map(|()| out),
        }
    }

    /// Whether it counts an index's keys ([`Self::of_count`]), each of whose
    /// results stands for an [`EMPTY`] document.
    pub(crate) fn counts_keys(&self) -> bool {
        self.keys_only
    }

    /// The next batch: up to `want` results (0: as many as fit) within
    /// `max_bytes`, after SKIP and LIMIT, with what it examined.
    pub(crate) fn next_batch(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
    ) -> Result<Batch, StorageError> {
        // A `getMore` restores the plan its last batch saved.
        if !self.first {
            self.yields.restored += 1;
            self.restore(storage)?;
        }
        let out = self.batch(storage, want, max_bytes, false, None);
        // A batch that leaves the cursor open saves the plan for the next
        // `getMore`: `find`'s profile entry counts its save, a `getMore`'s
        // is written before it (measured 8.2.11).
        let open = out.as_ref().is_ok_and(|b| !b.exhausted);
        if !self.first {
            self.shown = self.yields;
        }
        if open {
            self.yields.saved += 1;
        }
        if self.first {
            self.shown = self.yields;
        }
        self.first = false;
        out
    }

    /// Mark the stream as the read below a write's UPDATE or DELETE stage:
    /// a write of one is at its end after the work that returned its
    /// document, so its LIMIT is never worked again to find its end
    /// (measured 8.2.11: UPDATE and LIMIT each `works: 1`, RM-474).
    ///
    /// `indexes`: those the plan reads. `staged`: the write is a batched
    /// delete.
    pub(crate) fn for_write(&mut self, indexes: Vec<String>, staged: bool) {
        self.write = true;
        self.indexes = indexes;
        self.staged = staged;
    }

    /// The read is the query of a `$lookup` sub-pipeline, run by an executor
    /// of its own under the plan cache: its plan is multi-planned (the first
    /// runs of a shape) or run as the cached plan, either way in a trial
    /// period that works the plan until it ends or has returned
    /// `getTrialPeriodNumToReturn` results (101, or the query's limit), each
    /// work after a ping of the executor's own tracker
    /// (`MultiPlanStage::pickBestPlan`, `CachedPlanStage::pickBestPlan`,
    /// r8.2.11). The results are buffered, and the executor's `work()` calls
    /// that hand them out ping again, the one that finds the plan at its end
    /// among them when the trial found it so
    /// ([`Stream::ping_works`], RM-355).
    pub(crate) fn as_trial_executor(&mut self) {
        self.trial_marks.clear();
        let numbered = 101;
        self.trial_results = Some(self.limit.map_or(numbered, |l| l.min(numbered)));
        self.trial_limited = self.limit.is_some_and(|l| l <= numbered);
        self.trial_loads = self.limit.is_none();
    }

    /// The executor's trial runs when it is made, before the cursor stage asks
    /// for anything: the plan is worked until it has returned `numResults`
    /// results (`getTrialPeriodNumToReturn`, or the query's limit) or is at
    /// its end, and the results are buffered for the executor's own `work()`
    /// calls to hand out (`MultiPlanStage::pickBestPlan`, r8.2.11). The
    /// works that reached the last of them are noted here, which a read
    /// handed out one result at a time does not know until it gets there.
    pub(crate) fn read_ahead_trial(&mut self, storage: &dyn Storage) -> Result<(), StorageError> {
        let Some(numbered) = self.trial_results else {
            return Ok(());
        };
        if self.read_ahead || self.done || !self.stashed.is_empty() {
            return Ok(());
        }
        self.read_ahead = true;
        (self.keys, self.docs) = std::mem::take(&mut self.carried);
        let skip = self.skip.max(0) as usize;
        let want = (numbered as usize).saturating_add(skip);
        let found = self.read(storage, want, None)?;
        let reached = found.len() >= want;
        self.stashed.extend(found);
        self.carried = (self.keys, self.docs);
        if reached {
            if let Some(plan) = &self.plan {
                if let Some(r) = self.report_with(plan, Yields::default()) {
                    self.trial_marks.push((numbered, r.works));
                }
            }
        }
        Ok(())
    }

    /// The cursor stage asked the executor past its last result (its `work()`
    /// answered `IS_EOF`): the plan's end is known to it, and the pings that
    /// wait for that are made ([`Stream::ping_works`]).
    pub(crate) fn end_asked(&mut self) -> Result<(), StorageError> {
        if self.trial_results.is_none() || std::mem::replace(&mut self.end_found, true) {
            return Ok(());
        }
        self.ping_works()
    }

    /// The read is a `$lookup` sub-pipeline's query ([`Stream::as_trial_executor`]).
    pub(crate) fn is_trial_executor(&self) -> bool {
        self.trial_results.is_some()
    }

    /// The cursor stage knows the plan is at its end ([`Stream::end_asked`]).
    pub(crate) fn end_is_found(&self) -> bool {
        self.end_found
    }

    /// Whether the pings of a read left part-way between two batches are
    /// known as they are made ([`Stream::read_ahead_trial`]).
    pub(crate) fn pings_open_reads(&self) -> bool {
        self.read_ahead
    }

    /// The cursor that took this executor's results is about to let go of it
    /// part-way: mongod pings only the loads its cursor stage was asked to
    /// fill, so what the read goes on to find is counted only when it lies
    /// within the load of the last result taken ([`Stream::ping_works`]).
    pub(crate) fn abandoned_after_taking(&mut self) {
        self.abandoned_at = Some(self.produced);
    }

    /// Whether the plan's works are wanted as the `at`-th result is handed
    /// out: the trial's last result, and the last of each load of the cursor
    /// stage that follows it ([`Stream::ping_works`]).
    fn is_trial_mark(&self, at: i64) -> bool {
        let Some(numbered) = self.trial_results else {
            return false;
        };
        at == numbered
            || (self.trial_loads && at > numbered && {
                let (mut end, mut size) = (0, FIRST_LOAD);
                while end < at {
                    end += size;
                    size *= 2;
                }
                end == at
            })
    }

    /// The next result past the ones handed out whose works are wanted.
    fn next_trial_mark(&self) -> Option<i64> {
        let numbered = self.trial_results?;
        if self.produced < numbered {
            return Some(numbered);
        }
        if !self.trial_loads {
            return None;
        }
        let (mut end, mut size) = (0, FIRST_LOAD);
        while end <= self.produced {
            end += size;
            size *= 2;
        }
        Some(end)
    }

    /// The read is the front of a pipeline mongod runs in SBE: its pings
    /// are those of SBE's stages ([`sbe_works`]), and a plan whose stages
    /// this does not model makes the operation's `numYields` unknown.
    pub(crate) fn pings_as_sbe(&mut self) {
        self.sbe_pings = true;
    }

    /// The pings the executor's tracker had counted when its last batch
    /// ended are the ones the next ping goes on from ([`Self::sync_tracker`]
    /// puts them back after).
    pub(crate) fn resume_tracker(&self) {
        if self.sbe_find {
            secantus_core::deadline::set_yield_pings(self.tracker);
        }
    }

    /// The yield policy was pinged for a stage that is not this read's (a
    /// join's foreign side, read when its first row is asked for): the
    /// tracker the cursor keeps goes on from there.
    pub(crate) fn sync_tracker(&mut self) {
        if self.sbe_find {
            self.tracker = secantus_core::deadline::yield_pings();
        }
    }

    /// The read is a `find` cursor mongod runs in SBE: [`Self::pings_as_sbe`],
    /// and the cursor's own semantics ([`Stream::sbe_find`]).
    pub(crate) fn finds_as_sbe(&mut self) {
        self.sbe_pings = true;
        self.sbe_find = true;
    }

    /// The next of a write's documents, read as mongod's write stage pulls
    /// them from its plan (RM-323): up to `want` (0: no count limit), and
    /// none past the one that brings them to `max_bytes`, with what reading
    /// them examined. A read that fails part-way returns the documents it
    /// matched before the failure, with the failure, and ends there.
    ///
    /// `boundaries`: the documents are a batched delete's, which stages
    /// each in a `work()` call of its own and may yield before the next:
    /// the read yields where mongod's executor would, and each document
    /// carries the statement's yields when it was read (RM-501).
    pub(crate) fn pull_for_write(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
        boundaries: bool,
    ) -> (Result<Batch, StorageError>, Option<StorageError>) {
        self.failed = Some(None);
        self.boundaries = boundaries;
        let batch = self.batch(storage, want, max_bytes, true, None);
        self.boundaries = false;
        (batch, self.failed.take().flatten())
    }

    /// The executor's yield point between two pulls of a write
    /// ([`Self::pull_for_write`]), which holds no document it has yet to
    /// write. Every stage yielded as the last pull ended, so nothing read
    /// ahead is left to drop.
    pub(crate) fn yield_for_write(&mut self, storage: &dyn Storage) -> Result<(), StorageError> {
        let mut cx = Cx {
            storage,
            db: &self.db,
            coll: &self.coll,
            vars: &self.vars,
            keys: 0,
            docs: 0,
            want: 0,
            write: self.write,
            pace: std::mem::take(&mut self.pace),
            indexes: &self.indexes,
            holding: false,
            paused: false,
        };
        let yielded = cx.yielded();
        self.pace = cx.pace;
        yielded.map(|_| ())
    }

    /// What an aggregate's cursor stage buffers: up to `want` results, and
    /// no more once they hold `max_bytes` (the document that reaches it is
    /// kept, where a batch stops short of it: measured 8.2.11).
    pub(crate) fn next_buffer(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
    ) -> Result<Batch, StorageError> {
        self.restore(storage)?;
        self.batch(storage, want, max_bytes, true, None)
    }

    /// [`next_buffer`](Self::next_buffer) for a plan whose results are not
    /// the documents it reads: a result counts for what `weigh` says it
    /// weighs (mongod's cursor stage counts the approximate in-memory size
    /// of each `Document` its executor returns), the one that takes the
    /// buffer past `max_bytes` is kept, and the read goes a document at a
    /// time so none is read that the buffer will not hold.
    pub(crate) fn next_weighed_buffer(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
        weigh: Weigh,
    ) -> Result<Batch, StorageError> {
        self.restore(storage)?;
        self.batch(storage, want, max_bytes, true, Some(weigh))
    }

    /// Restore the plan for another batch, which fails before it returns
    /// anything, a document held over from the last one included, when a
    /// scan cannot go on ([`CollScan::check_position`]).
    fn restore(&self, storage: &dyn Storage) -> Result<(), StorageError> {
        if self.done {
            return Ok(());
        }
        self.root.check_position(storage, &self.db, &self.coll)
    }

    /// Whether the collection scan read past its far end: a tailable one
    /// has nothing to wait for then.
    pub(crate) fn passed_end(&self) -> bool {
        self.root.passed_end()
    }

    /// Run the plan, as `explain` does, until it has returned `upto`
    /// results (`None`: to its end), keeping none of them: how many there
    /// were.
    pub(crate) fn run(
        &mut self,
        storage: &dyn Storage,
        upto: Option<usize>,
    ) -> Result<usize, StorageError> {
        let mut n = 0;
        while upto.is_none_or(|u| n < u) {
            let want = upto.map_or(CHUNK, |u| (u - n).min(CHUNK));
            let batch = self.batch(storage, want, usize::MAX, false, None)?;
            n += batch.docs.len();
            if batch.exhausted {
                break;
            }
        }
        Ok(n)
    }

    /// mongod's trial of the plan against the others that could answer the
    /// query, as the winner ran it (RM-349): its first `results` results
    /// past its skip read now, as the command reads them, and held for the
    /// batches that follow, which return them before they read on from
    /// where the trial stopped. A winner that `ended` in its trial read
    /// everything it returns. What the trial examined is counted by the
    /// first batch. `cached`: the plan, when it is the plan cache's, which
    /// mongod runs under a CACHED_PLAN stage.
    pub(crate) fn buffer_trial(
        &mut self,
        storage: &dyn Storage,
        results: usize,
        ended: bool,
        cached: Option<&Node>,
    ) -> Result<(), StorageError> {
        self.keys = 0;
        self.docs = 0;
        // A winner that ran out read to its end, or to its LIMIT, which a
        // trial finds at its end too: `None` reads on to the end.
        let skip = self.skip.max(0) as usize;
        let want = match (ended, self.limit) {
            (true, None) => None,
            (true, Some(limit)) => Some((limit.max(0) as usize).saturating_add(skip)),
            (false, _) => Some(results.saturating_add(skip)),
        };
        let mut past = 0;
        if want != Some(0) {
            let found = self.read(storage, want.unwrap_or(0), None)?;
            // A LIMIT the trial filled is at its end from then on.
            past = found.len().saturating_sub(skip) as i64;
            self.limit_reached |= self.limit.is_some_and(|limit| past >= limit);
            self.stashed.extend(found);
        }
        self.done |= ended;
        self.ran_out = ended && self.done;
        if let Some(plan) = cached {
            // The plan's SKIP ran in the trial: what it skipped is behind it.
            let skipped = (self.skip.max(0) as usize).min(self.stashed.len());
            self.stashed.drain(..skipped);
            self.skip -= skipped as i64;
            if let Some(at) = self.top(plan, Yields::default(), false, false) {
                self.cached = Some(CachedRun {
                    results: past,
                    left: past,
                    works: at.works,
                    need_time: at.stats.work.map_or(0, |w| w.need_time),
                    ..Default::default()
                });
                // The plan's trial ran to its end, or filled its LIMIT: it
                // is never worked again (measured 8.2.11).
                if at.eof {
                    self.done = true;
                    self.ran_out = true;
                }
            }
        }
        self.carried = (self.keys, self.docs);
        Ok(())
    }

    /// The plan's works so far, as [`Stream::tried_run`] counts from.
    pub(crate) fn works(&self, plan: &Node) -> i64 {
        self.report_with(plan, Yields::default())
            .map_or(0, |r| r.works)
    }

    /// A write's read, now that it is done: `at` the plan's works
    /// when its trial stopped, `handed` the trial's results the write took.
    pub(crate) fn tried_run(&self, plan: &Node, at: i64, handed: i64) -> TriedRun {
        TriedRun {
            works: (self.works(plan) - at + handed).max(1),
            cached: self.cached,
        }
    }

    /// The read below a write, its trial buffered. A write whose plan is at
    /// its end, with nothing to insert, is at its end too, and never works
    /// the plan its trial ran out again; an upsert that matched nothing
    /// does (measured 8.2.11).
    pub(crate) fn ends_with_trial(&mut self, upsert: bool) {
        if !upsert || !self.stashed.is_empty() {
            self.ran_out = false;
        }
    }

    /// [`Stream::ends_with_trial`] for a batched delete, which works its
    /// plan until that says it is at its end, the plan its trial ran out
    /// included (measured 8.2.11).
    pub(crate) fn works_to_end(&mut self) {
        self.drains = true;
    }

    /// Where a batched delete's executor may yield, before a `work()` call
    /// that reads nothing: one that takes a result its trial buffered, or
    /// finds the plan its trial ran out at its end. `false`: the statement
    /// is out of time, which ends the read as a failure reading does
    /// ([`Stream::read`]).
    fn boundary(&mut self) -> Result<bool, StorageError> {
        if !self.boundaries || secantus_core::deadline::yield_point().is_ok() {
            return Ok(true);
        }
        self.done = true;
        self.ran_out = false;
        self.stashed.clear();
        match &mut self.failed {
            Some(failed) => {
                *failed = Some(out_of_time());
                Ok(false)
            }
            None => Err(out_of_time()),
        }
    }

    /// The command ends with no batch read (`batchSize: 0`): the plan
    /// yields, and what the trial examined is the command's to count.
    pub(crate) fn save_trial(&mut self) -> (i64, i64) {
        self.ran_out = false;
        let (mut keys, docs) = std::mem::take(&mut self.carried);
        if let Some(at) = self.root.yield_now() {
            keys = at;
        }
        (keys, docs)
    }

    /// The executor's `work()` calls since the last batch, each preceded
    /// by mongod's `shouldYieldOrInterrupt`: one ping of its yield policy,
    /// which yields once `internalQueryExecYieldIterations` of them have
    /// passed. The works are the root stage's, counted as its statistics
    /// count them (RM-355).
    fn ping_works(&mut self) -> Result<(), StorageError> {
        if secantus_core::deadline::yield_iterations() < 0 {
            return Ok(());
        }
        let Some(plan) = &self.plan else {
            return Ok(());
        };
        // mongod's express executor has no yield policy to ping: it reads
        // its one document and is done (measured 8.2.11 with 1 iteration, an
        // `_id` equality over any number of documents yields 0).
        if matches!(plan, Node::Express { .. } | Node::IdHack(_)) {
            return Ok(());
        }
        let Some(report) = self.report_with(plan, Yields::default()) else {
            return Ok(());
        };
        if let Some(numbered) = self.trial_results {
            // The executor's pings, from the trial on, are counted as the
            // read reaches them: the trial's once its results are buffered
            // ([`Stream::read_ahead_trial`]), each load's once the cursor
            // stage has been handed it, the plan's last once the read has
            // found its end (RM-355).
            let ended = report.eof_work;
            // The cursor stage knows the plan is at its end once a load it
            // asked for came back short, or empty: not when the trial read
            // the plan out, before the stage asked for anything.
            let end_found = ended && self.end_found;
            let results = report.advanced;
            let trial_ended = ended && results < numbered;
            let limited = ended && self.trial_limited && results == numbered;
            let marked = |at: i64| {
                self.trial_marks
                    .iter()
                    .find_map(|&(produced, works)| (produced == at).then_some(works))
            };
            // A cursor that let go of the executor part-way asked for no load
            // past the one holding the last result it took: the pings of
            // the loads after it were never made (`DocumentSourceCursor::
            // pullDataFromExecutor` pulls a load only when its buffer is
            // spent), though the plan was read to its end here. The load
            // that holds it was pulled whole, to its count, so it did not
            // find the plan's end either.
            let stops_at = self.abandoned_at.filter(|_| self.trial_loads).map(|taken| {
                let (mut end, mut size) = (0, FIRST_LOAD);
                while end < taken.max(1) {
                    end += size;
                    size *= 2;
                }
                end
            });
            // The trial's works are the plan's up to its end or its
            // `numResults`-th result, and the policy's tracker starts again
            // when the plan is chosen (`resetTimer`): the pings after the
            // trial count from nothing. The works that reached that result
            // were counted as it was handed out ([`Stream::trial_marks`]).
            let reached = if limited {
                // The plan's last work, the limit's end, is the executor's.
                Some(report.works - 1)
            } else {
                marked(numbered)
            };
            let iterations = secantus_core::deadline::yield_iterations();
            if !ended && !self.read_ahead {
                // A read whose trial was not read ahead is counted once the
                // plan has been read to its end: not yet.
                return Ok(());
            }
            if !ended && (self.trial_limited || reached.is_none()) {
                // The works that reached the end of the limit are not known
                // until the plan is read to its end.
                secantus_core::deadline::yields_unmodelled();
                return Ok(());
            }
            if iterations > 1 && !trial_ended && reached.is_none() {
                secantus_core::deadline::yields_unmodelled();
                return Ok(());
            }
            let total = report.works + results.min(numbered) + i64::from(trial_ended);
            if ended {
                self.pinged = total;
            }
            let trial = if trial_ended {
                report.works
            } else {
                reached.unwrap_or(total)
            };
            // The executor's pings, a tracker for each load of its cursor
            // stage (`DocumentSourceCursor::pullDataFromExecutor`: 32
            // results, then twice as many, where no `$limit` was pushed
            // down), counting a result of the trial's buffer as one ping and
            // the plan's later works as they come.
            let executor = total - trial;
            let mut parts = vec![trial];
            if self.trial_loads {
                let (mut handed, mut size, mut load_end) = (0, FIRST_LOAD, 0);
                let mut missing = false;
                let mut stopped = false;
                // The results the cursor stage has been handed: the plan's
                // own, once it is read to its end.
                let have = if end_found { results } else { self.produced };
                loop {
                    load_end += size;
                    size *= 2;
                    if load_end > have {
                        break;
                    }
                    let at = if load_end <= numbered {
                        Some(load_end)
                    } else {
                        marked(load_end).map(|works| numbered + works - trial)
                    };
                    let Some(at) = at else {
                        missing = true;
                        break;
                    };
                    parts.push(at - handed);
                    handed = at;
                    if stops_at == Some(load_end) {
                        stopped = true;
                        break;
                    }
                }
                if missing {
                    // The works at a load's end were not noted: only the
                    // sum is known.
                    if iterations > 1 || !end_found {
                        secantus_core::deadline::yields_unmodelled();
                        return Ok(());
                    }
                    parts = vec![total];
                } else if end_found && !stopped {
                    parts.push(executor - handed);
                }
            } else if end_found {
                parts.push(executor);
            }
            // Each tracker is the executor's own, a new one for each; those
            // pinged by an earlier batch are not pinged again.
            let outer = secantus_core::deadline::yield_pings();
            let mut pinged = Ok(false);
            let done = self.parts_pinged.min(parts.len());
            for &n in &parts[done..] {
                secantus_core::deadline::set_yield_pings(0);
                pinged = secantus_core::deadline::counted_again(|| {
                    secantus_core::deadline::work_units(n)
                })
                .map_err(|_| out_of_time());
                if pinged.is_err() {
                    break;
                }
            }
            self.parts_pinged = parts.len().max(done);
            secantus_core::deadline::set_yield_pings(outer);
            return pinged.map(|_| ());
        }
        let works = if self.sbe_pings {
            match sbe_works(plan, &report.stats, report.eof, report.works > 0) {
                Some(works) => {
                    secantus_core::deadline::sbe_front_pinged();
                    works
                }
                None => {
                    secantus_core::deadline::yields_unmodelled();
                    return Ok(());
                }
            }
        } else {
            report.works
        };
        let new = works - self.pinged;
        self.pinged = works;
        // A `getMore` starts the executor's tracker again (measured on
        // mongod 8.2.11, 2026-12-15: batches of 60 over 250 documents, with
        // 100 iterations, never yield): the pings are an operation's.
        if self.sbe_find {
            // The executor of a slot-based cursor is saved and restored
            // around a `getMore` with its tracker, which counts on where it
            // stopped (measured 8.2.11, 2026-12-16: batches of two at three
            // iterations yield 0, 1, 0).
            secantus_core::deadline::set_yield_pings(self.tracker);
        }
        let pinged = secantus_core::deadline::work_units(new).map_err(|_| out_of_time());
        if self.sbe_find {
            self.tracker = secantus_core::deadline::yield_pings();
        }
        pinged?;
        Ok(())
    }

    fn batch(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
        reaching: bool,
        weigh: Option<Weigh>,
    ) -> Result<Batch, StorageError> {
        (self.keys, self.docs) = std::mem::take(&mut self.carried);
        // A cursor the limit filled exactly: this call finds the limit at
        // its end, and the cursor is done.
        self.limit_open = false;
        let result = self.fill(storage, want, max_bytes, reaching, weigh);
        if let Ok(out) = &result {
            if self.done && self.stashed.is_empty() && (want == 0 || out.len() < want) {
                self.end_found = true;
            }
        }
        let result = result.and_then(|out| self.ping_works().map(|()| out));
        // The batch is over: every stage yields, keeping only its position;
        // what was read ahead is read again by the next batch, and counted
        // there.
        if let Some(keys) = self.root.yield_now() {
            self.keys = keys;
        }
        let out = result?;
        let exhausted = self.done
            && self.stashed.is_empty()
            && !(self.drains && self.ran_out)
            && !self.limit_open;
        let mut batch = Batch {
            docs: Vec::with_capacity(out.len()),
            rids: Vec::with_capacity(out.len()),
            keys: Vec::with_capacity(out.len()),
            covered: Vec::with_capacity(out.len()),
            yields: Vec::with_capacity(out.len()),
            exhausted,
            keys_examined: self.keys,
            docs_examined: self.docs,
        };
        for found in out {
            let key = match (&found.entry, self.want_keys) {
                (Some(entry), true) => Some(key_document(entry, &found.doc)?),
                _ => None,
            };
            batch.docs.push(found.doc);
            batch.rids.push(found.rid);
            batch.keys.push(key);
            batch.covered.push(
                found
                    .entry
                    .as_ref()
                    .filter(|_| found.from_keys)
                    .map(|e| e.meta.key.clone()),
            );
            batch.yields.push(found.yields);
        }
        Ok(batch)
    }

    fn fill(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
        reaching: bool,
        weigh: Option<Weigh>,
    ) -> Result<Vec<Found>, StorageError> {
        let weighing = weigh.filter(|_| reaching);
        let mut out: Vec<Found> = Vec::new();
        let mut bytes = 0usize;
        let left = |out: &Vec<Found>, limit: Option<i64>| -> usize {
            let by_limit = limit.map(|l| l.max(0) as usize);
            let by_want = (want > 0).then(|| want - out.len());
            match (by_limit, by_want) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => 0,
            }
        };
        'fill: loop {
            if want > 0 && out.len() >= want {
                break;
            }
            if self.limit == Some(0) {
                self.done = true;
                break;
            }
            let mut fresh: VecDeque<Found> = std::mem::take(&mut self.stashed);
            let buffered = !fresh.is_empty();
            if fresh.is_empty() {
                if self.done {
                    if self.ran_out && !self.boundary()? {
                        break;
                    }
                    // The work that finds the trial's winner at its end
                    // again: the topmost stage's own, which asks no input.
                    // Under a CACHED_PLAN, the work is that stage's: it
                    // finds the plan at its end without working it.
                    if self.first && std::mem::take(&mut self.ran_out) {
                        if let Some(c) = &mut self.cached {
                            c.eof_work = true;
                        } else {
                            let t = self.root.tally_mut();
                            t.own += 1;
                            t.eof_again += 1;
                        }
                    }
                    break;
                }
                // With no count to fill, a chunk at a time until the bytes
                // are spent; skipped results are read too.
                let ask = match left(&out, self.limit) {
                    _ if weighing.is_some() => (self.skip.max(0) as usize).saturating_add(1),
                    0 => CHUNK,
                    n => n.saturating_add(self.skip.max(0) as usize),
                };
                // A read in a trial executor stops at each result whose works
                // are wanted, so that they are those that reached it.
                let ask = match self.next_trial_mark() {
                    Some(at) => {
                        let to_mark = ((at - self.produced).max(1) as usize)
                            .saturating_add(self.skip.max(0) as usize);
                        if ask == 0 || ask > to_mark {
                            to_mark
                        } else {
                            ask
                        }
                    }
                    _ => ask,
                };
                // A buffer stops reading at the document that fills it, a
                // batch at the one it does not hold.
                let budget = (self.skip <= 0 && weighing.is_none()).then(|| {
                    max_bytes
                        .saturating_sub(bytes)
                        .saturating_add(usize::from(!reaching))
                });
                self.holding = self.boundaries && !self.staged && !out.is_empty();
                fresh = self.read(storage, ask, budget)?.into();
                if fresh.is_empty() && !self.paused {
                    self.done = true;
                    break;
                }
            }
            while !fresh.is_empty() {
                if buffered && !self.boundary()? {
                    break 'fill;
                }
                let Some(found) = fresh.pop_front() else {
                    break;
                };
                if self.skip > 0 {
                    self.skip -= 1;
                    continue;
                }
                // A CACHED_PLAN hands its trial's results out first.
                if let Some(c) = &mut self.cached {
                    if !std::mem::take(&mut c.held) {
                        c.left = (c.left - 1).max(0);
                    }
                }
                if !reaching && !out.is_empty() && bytes + found.doc.len() > max_bytes {
                    // The executor holds it: the stage has handed it out.
                    if let Some(c) = &mut self.cached {
                        c.held = true;
                    }
                    fresh.push_front(found);
                    self.stashed = fresh;
                    break 'fill;
                }
                let weight = weighing
                    .and_then(|w| w(&found.doc))
                    .unwrap_or(found.doc.len());
                bytes += weight + self.held_bytes();
                out.push(found);
                self.produced += 1;
                if self.is_trial_mark(self.produced) {
                    if let Some(plan) = &self.plan {
                        if let Some(r) = self.report_with(plan, Yields::default()) {
                            self.trial_marks.push((self.produced, r.works));
                        }
                    }
                }
                if let Some(l) = &mut self.limit {
                    *l -= 1;
                    if *l == 0 {
                        self.done = true;
                        self.stashed.clear();
                        self.limit_reached = true;
                        // `find`'s executor works the LIMIT once more, which
                        // finds it at its end; a `getMore`'s does not, nor
                        // does a write's, whose stage is done after the
                        // work that returned its document (RM-474). A
                        // CACHED_PLAN over the LIMIT finds that itself.
                        // (SBE's `LIMIT` is at its end only for the call
                        // that finds it so: a batch it fills exactly leaves
                        // the cursor open, and the work is nobody's.)
                        self.limit_open = self.sbe_find && want > 0 && out.len() >= want;
                        let eof_work = self.first && !self.write;
                        match &mut self.cached {
                            Some(c) => c.eof_work |= eof_work,
                            None => self.limit_eof_work = eof_work,
                        }
                        break 'fill;
                    }
                }
                if (want > 0 && out.len() >= want)
                    || (reaching
                        && (bytes > max_bytes || (bytes == max_bytes && weighing.is_none())))
                {
                    self.stashed = fresh;
                    break 'fill;
                }
            }
            // A write takes what the read holds before the read yields.
            if std::mem::take(&mut self.paused) {
                break;
            }
        }
        Ok(out)
    }
}

impl Stream {
    /// The run so far as mongod's profile entry gives it (`execStats`),
    /// with the yields the last batch's entry reports (RM-359). `plan` is
    /// the one the stream was made from.
    pub(crate) fn exec_stats(&self, plan: &Node) -> Option<Document> {
        let run = self.report_with(plan, self.shown)?;
        let stages = exec_stats_doc(plan, &run.stats);
        Some(match &self.cached {
            Some(c) => cached_plan_doc(c, &run, self.shown, stages),
            None => stages,
        })
    }

    /// What each stage of `plan` did, yielding `y` times.
    pub(crate) fn report_with(&self, plan: &Node, y: Yields) -> Option<Report> {
        let mut out = self.top(plan, y, false, false)?;
        self.waited(&mut out.stats);
        Some(out)
    }

    /// The work a scan of the oplog waited in, which was a work of each
    /// stage above it too and which none of them returned from
    /// (`NEED_YIELD`). There is one scan below them all.
    fn waited(&self, stats: &mut Stats) {
        let n = self.root.waited();
        let mut at = (n > 0).then_some(stats);
        while let Some(stage) = at {
            if let Some(w) = stage.work.as_mut() {
                w.need_yield += n;
                w.need_time -= n;
            }
            at = stage.children.first_mut();
        }
    }

    /// A `count`'s run: its COUNT stage over the stream's, which counted
    /// `counted` after the results it skipped. The COUNT works once more when
    /// it reaches its limit, finding itself at its end (measured 8.2.11).
    pub(crate) fn count_stats(&self, plan: &Node, counted: i64) -> Option<Document> {
        let stats = self.count_run(plan, counted)?;
        Some(exec_stats_doc(plan, &stats))
    }

    /// [`Self::count_stats`], as the stages counted it.
    pub(crate) fn count_run(&self, plan: &Node, counted: i64) -> Option<Stats> {
        let Node::Count(input) = plan else {
            return None;
        };
        let skipped = self.skip_given - self.skip.max(0);
        let c = self.top(input, Yields::default(), false, false)?;
        let works = c.works + i64::from(self.limit_reached);
        let mut extra = Document::new();
        extra.insert("nCounted", num(counted));
        extra.insert("nSkipped", num(skipped));
        let mut stats = Stats {
            n_returned: 0,
            keys: 0,
            docs: 0,
            extra,
            children: vec![c.stats],
            work: Some(work_counts(
                works,
                0,
                true,
                true,
                &Tally::default(),
                Yields::default(),
                c.millis,
            )),
        };
        self.waited(&mut stats);
        Some(stats)
    }

    /// The stages the stream runs for those above the plan's first FETCH or
    /// scan: a projection passes each result on, SKIP and LIMIT are the
    /// stream's own `skip` and `limit` (as `of_plan_with` takes them).
    fn top(&self, node: &Node, y: Yields, limited: bool, skipped: bool) -> Option<Report> {
        match node {
            Node::Projection { input, .. }
            | Node::ReturnKey(input)
            | Node::SortKeyGenerator(input)
            | Node::Subplan(input) => {
                let c = self.top(input, y, limited, skipped)?;
                Some(pass(c, y))
            }
            Node::Limit(_, input) if !limited && !skipped => {
                let c = self.top(input, y, true, skipped)?;
                let works = c.works + i64::from(self.limit_eof_work);
                let eof = self.limit_reached || c.eof;
                let eof_work = self.limit_eof_work || c.eof_work;
                // The work that found a plan at its end again is the LIMIT's
                // end too, not a work that needs more time (measured 8.2.11).
                let passed_on = Tally {
                    eof_again: self.root.tally().eof_again,
                    ..Default::default()
                };
                Some(Report {
                    stats: Stats {
                        n_returned: c.advanced,
                        work: Some(work_counts(
                            works, c.advanced, eof, eof_work, &passed_on, y, c.millis,
                        )),
                        children: vec![c.stats],
                        ..Default::default()
                    },
                    works,
                    advanced: c.advanced,
                    eof,
                    eof_work,
                    millis: c.millis,
                })
            }
            Node::Skip(_, input) if !skipped => {
                let c = self.top(input, y, limited, true)?;
                // Each result skipped is a work that needs more time.
                let advanced = c.advanced - (self.skip_given - self.skip.max(0));
                Some(Report {
                    stats: Stats {
                        n_returned: advanced,
                        work: Some(work_counts(
                            c.works,
                            advanced,
                            c.eof,
                            c.eof_work,
                            &Tally::default(),
                            y,
                            c.millis,
                        )),
                        children: vec![c.stats],
                        ..Default::default()
                    },
                    works: c.works,
                    advanced,
                    eof: c.eof,
                    eof_work: c.eof_work,
                    millis: c.millis,
                })
            }
            _ => report(node, &self.root, y),
        }
    }
}

/// What a stage of a run did, as its parent counts from it: its statistics
/// and its `CommonStats` (RM-359).
#[derive(Clone, Debug)]
pub(crate) struct Report {
    pub stats: Stats,
    works: i64,
    advanced: i64,
    eof: bool,
    eof_work: bool,
    millis: i64,
}

impl Report {
    /// A run whose stages counted `stats`, which took it to its end or, for
    /// a write of one document, to that document.
    pub(crate) fn of_run(stats: Stats) -> Self {
        let work = stats.work.unwrap_or_default();
        Report {
            works: work.works,
            advanced: work.advanced,
            eof: work.eof,
            eof_work: work.eof,
            millis: 0,
            stats,
        }
    }
}

/// mongod's `CommonStats` for a stage: every work advanced, needed more
/// time, or returned EOF (the one that waits is told apart after:
/// [`Stream::waited`]).
fn work_counts(
    works: i64,
    advanced: i64,
    eof: bool,
    eof_work: bool,
    t: &Tally,
    y: Yields,
    millis: i64,
) -> WorkCounts {
    WorkCounts {
        works,
        advanced,
        need_time: works - advanced - i64::from(eof_work) - t.eof_again,
        need_yield: 0,
        eof,
        seeks: t.seeks,
        dups_tested: t.dups_tested,
        dups_dropped: t.dups_dropped,
        saved: y.saved,
        restored: y.restored,
        millis,
    }
}

/// A stage that passes each result of its input on: a projection's.
fn pass(c: Report, y: Yields) -> Report {
    Report {
        stats: Stats {
            n_returned: c.advanced,
            work: Some(work_counts(
                c.works,
                c.advanced,
                c.eof,
                c.eof_work,
                &Tally::default(),
                y,
                c.millis,
            )),
            children: vec![c.stats],
            ..Default::default()
        },
        ..c
    }
}

/// A scan: every work its own.
fn leaf(t: &Tally, y: Yields, extra: Document) -> Report {
    Report {
        stats: Stats {
            n_returned: t.advanced,
            keys: t.keys,
            docs: t.docs,
            extra,
            children: Vec::new(),
            work: Some(work_counts(
                t.own, t.advanced, t.eof_work, t.eof_work, t, y, t.millis,
            )),
        },
        works: t.own,
        advanced: t.advanced,
        eof: t.eof_work,
        eof_work: t.eof_work,
        millis: t.millis,
    }
}

/// A stage that hands its works down: its inputs' works and its own.
fn above(stage: &Stage, t: &Tally, children: Vec<Report>, extra: Document, y: Yields) -> Report {
    let works = children.iter().map(|c| c.works).sum::<i64>() + t.own;
    let eof = stage.is_eof();
    Report {
        stats: Stats {
            n_returned: t.advanced,
            keys: 0,
            docs: t.docs,
            extra,
            children: children.into_iter().map(|c| c.stats).collect(),
            work: Some(work_counts(
                works, t.advanced, eof, t.eof_work, t, y, t.millis,
            )),
        },
        works,
        advanced: t.advanced,
        eof,
        eof_work: t.eof_work,
        millis: t.millis,
    }
}

fn dups(t: &Tally) -> Document {
    doc! { "dupsTested": num(t.dups_tested), "dupsDropped": num(t.dups_dropped) }
}

/// What `stage`, running `node` of the plan, did.
fn report(node: &Node, stage: &Stage, y: Yields) -> Option<Report> {
    match (node, stage) {
        (
            Node::Projection { input, .. }
            | Node::ReturnKey(input)
            | Node::SortKeyGenerator(input)
            | Node::Subplan(input),
            _,
        ) => Some(pass(report(input, stage, y)?, y)),
        // The FETCH that reads a fetching DISTINCT_SCAN's documents is the
        // scan's own (`isFetching`).
        (
            Node::DistinctScan(_, _, fetching),
            Stage::Fetch {
                input, t: fetch, ..
            },
        ) => {
            let Stage::Ix(scan) = input.as_ref() else {
                return None;
            };
            let mut extra = Document::new();
            super::exec::fixed_extra(node, &mut extra);
            if *fetching {
                extra.insert("docsExamined", num(fetch.docs));
            }
            let mut r = leaf(&scan.t, y, extra);
            r.stats.docs = fetch.docs;
            Some(r)
        }
        // This store reads the document a covered plan answers from: no
        // stage of mongod's.
        (
            _,
            Stage::Fetch {
                counted: false,
                input,
                ..
            },
        ) if !matches!(node, Node::Fetch { .. }) => report(node, input, y),
        (Node::Express { .. } | Node::IdHack(_), Stage::Point { t, .. }) => Some(Report {
            stats: Stats {
                n_returned: t.advanced,
                keys: t.keys,
                docs: t.docs,
                ..Default::default()
            },
            works: 1,
            advanced: t.advanced,
            eof: true,
            eof_work: true,
            millis: t.millis,
        }),
        (Node::CollScan { .. }, Stage::Coll(scan)) => Some(leaf(&scan.t, y, Document::new())),
        (Node::IxScan(_) | Node::CountScan(_), Stage::Ix(scan)) => {
            Some(leaf(&scan.t, y, Document::new()))
        }
        (Node::Fetch { input: n, .. }, Stage::Fetch { input, t, .. }) => {
            let c = report(n, input, y)?;
            let held = doc! { super::exec::HELD: num(t.held) };
            Some(above(stage, t, vec![c], held, y))
        }
        (Node::Skip(_, n), Stage::Skip { input, t, .. }) => {
            let c = report(n, input, y)?;
            Some(above(stage, t, vec![c], Document::new(), y))
        }
        (Node::Or(nodes), Stage::Or { inputs, t, .. }) => {
            let children = children_of(nodes, inputs, y)?;
            Some(above(stage, t, children, dups(t), y))
        }
        (Node::SortMerge { inputs: nodes, .. }, Stage::Merge(merge)) => {
            let children = children_of(nodes, &merge.inputs, y)?;
            Some(above(stage, &merge.t, children, dups(&merge.t), y))
        }
        (
            Node::Sort { input: n, .. },
            Stage::SortKeys {
                input,
                t,
                report: counted,
                ..
            }
            | Stage::SortDocs {
                input,
                t,
                report: counted,
                ..
            },
        ) => {
            let c = report(n, input, y)?;
            let mut extra = Document::new();
            if let Some(r) = counted {
                super::exec::sort_extra(&mut extra, r);
            }
            super::exec::fixed_extra(node, &mut extra);
            Some(above(stage, t, vec![c], extra, y))
        }
        _ => None,
    }
}

fn children_of(nodes: &[Node], stages: &[Stage], y: Yields) -> Option<Vec<Report>> {
    if nodes.len() != stages.len() {
        return None;
    }
    nodes
        .iter()
        .zip(stages)
        .map(|(n, s)| report(n, s, y))
        .collect()
}

/// A run's stages as a profile entry's `execStats`: a streamed plan is
/// never one the plan cache chose (only a contested plan is cached), and a
/// projection's `transformBy` is `{}` there, where `explain` gives the
/// projection (measured 8.2.11).
pub(crate) fn exec_stats_doc(plan: &Node, stats: &Stats) -> Document {
    fn blank_projections(stage: &mut Document) {
        if stage.contains_key("transformBy") {
            stage.insert("transformBy", Document::new());
        }
        if let Ok(input) = stage.get_document_mut("inputStage") {
            blank_projections(input);
        }
        if let Ok(inputs) = stage.get_array_mut("inputStages") {
            for input in inputs.iter_mut() {
                if let Bson::Document(d) = input {
                    blank_projections(d);
                }
            }
        }
    }
    let mut out = doc! { "isCached": false };
    out.extend(plan.to_doc(Some(stats)));
    blank_projections(&mut out);
    out
}

/// The CACHED_PLAN mongod runs the plan cache's plan under, over the plan's
/// `stages` as they ran (`run`): each result it handed out took it one
/// work, from its trial's buffer or from the plan, and every work of the
/// plan's after the trial is one of its own, as is the work that finds the
/// plan at its end (measured 8.2.11). It is not `isCached`, there.
fn cached_plan_doc(c: &CachedRun, run: &Report, y: Yields, mut stages: Document) -> Document {
    stages.remove("isCached");
    let need_time = run.stats.work.map_or(0, |w| w.need_time) - c.need_time;
    let advanced = run.advanced - c.left;
    let works = (c.results - c.left) + (run.works - c.works) + i64::from(c.eof_work);
    doc! {
        "isCached": false,
        "stage": "CACHED_PLAN",
        "nReturned": num(advanced),
        "executionTimeMillisEstimate": num(run.millis),
        "works": num(works),
        "advanced": num(advanced),
        "needTime": num(need_time),
        "needYield": 0_i32,
        "saveState": num(y.saved),
        "restoreState": num(y.restored),
        "isEOF": i32::from(c.left == 0 && run.eof),
        "inputStage": stages,
    }
}

/// A `count` answered from the collection's record count: mongod's
/// RECORD_STORE_FAST_COUNT, one work (measured 8.2.11).
pub(crate) fn fast_count_stats(counted: i64, skipped: i64) -> Document {
    let mut extra = Document::new();
    extra.insert("nCounted", num(counted));
    extra.insert("nSkipped", num(skipped));
    let stats = Stats {
        extra,
        work: Some(work_counts(
            1,
            0,
            true,
            true,
            &Tally::default(),
            Yields::default(),
            0,
        )),
        ..Default::default()
    };
    exec_stats_doc(&Node::FastCount, &stats)
}

/// The read of a write's documents, kept for its profile entry until the
/// write is done (RM-359): the write's plan, what its read did, and when
/// the write started, on the stages' clock.
#[derive(Clone, Debug)]
pub(crate) struct WriteRun {
    pub plan: Node,
    pub read: Option<Report>,
    /// An `_id` point write's keys and documents examined.
    pub examined: i64,
    pub started_ms: i64,
    /// `batchedDeletesTargetBatchDocs` as the write ran, 0 for no limit.
    pub delete_batch_docs: i64,
    /// A write whose plan was contested: what came after its trial.
    pub tried: Option<TriedRun>,
}

/// A write's read past its plan's trial (RM-363): the write stage's
/// works are its own, not the trial's, and the plan cache's plan runs
/// under a CACHED_PLAN (measured 8.2.11).
#[derive(Clone, Debug)]
pub(crate) struct TriedRun {
    /// The works the write stage did: a trial's result handed out, or the
    /// plan's own past its trial, and one when there was neither.
    works: i64,
    cached: Option<CachedRun>,
}

/// What a write did, as its stage reports it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Wrote {
    pub matched: i64,
    pub modified: i64,
    pub upserted: i64,
    pub deleted: i64,
    /// A `findAndModify` handed a document back.
    pub returned: bool,
}

impl WriteRun {
    /// The write's `execStats`: its UPDATE or DELETE over the read, whose
    /// stages yield around each document written -- once per batch of a
    /// BATCHED_DELETE -- and whose works are the read's; the write returns
    /// EOF in its last work unless it hands a document back (measured
    /// 8.2.11).
    pub(crate) fn exec_stats(&self, wrote: &Wrote) -> Option<Document> {
        // A findAndModify's projection of what its write returns, which does
        // the write's works (measured 8.2.11, 2026-12-29).
        if let Node::Projection { name, input, .. } = &self.plan {
            let write = WriteRun {
                plan: input.as_ref().clone(),
                ..self.clone()
            }
            .exec_stats(wrote)?;
            let mut out = doc! { "isCached": false, "stage": *name };
            let mut under = Document::new();
            for (key, value) in write {
                match key.as_str() {
                    "isCached" => continue,
                    "nReturned"
                    | "executionTimeMillisEstimate"
                    | "works"
                    | "advanced"
                    | "needTime"
                    | "needYield"
                    | "saveState"
                    | "restoreState"
                    | "isEOF" => {
                        out.insert(key.clone(), value.clone());
                    }
                    _ => {}
                }
                under.insert(key, value);
            }
            out.insert("transformBy", Document::new());
            out.insert("inputStage", under);
            return Some(out);
        }
        let millis = coarse_ms() - self.started_ms;
        let (writes, extra, input) = match &self.plan {
            Node::ExpressWrite { index, delete, .. } => {
                let mut extra = Document::new();
                extra.insert(
                    "nWouldModify",
                    num(if *delete { 0 } else { wrote.modified }),
                );
                extra.insert("nWouldUpsert", num(wrote.upserted));
                extra.insert("nWouldDelete", num(wrote.deleted));
                let stats = Stats {
                    n_returned: i64::from(wrote.returned),
                    keys: if index.clustered.is_some() {
                        0
                    } else {
                        self.examined
                    },
                    docs: self.examined,
                    extra,
                    ..Default::default()
                };
                return Some(exec_stats_doc(&self.plan, &stats));
            }
            Node::Update(input) => {
                let mut extra = Document::new();
                extra.insert("nMatched", num(wrote.matched));
                extra.insert("nWouldModify", num(wrote.modified));
                extra.insert("nWouldUpsert", num(wrote.upserted));
                (wrote.matched, extra, input)
            }
            Node::Delete { batched, input } => {
                let mut extra = Document::new();
                extra.insert("nWouldDelete", num(wrote.deleted));
                // A BATCHED_DELETE commits, and its input yields, once per
                // batch, counted here by its document target alone.
                let yields = if *batched {
                    match self.delete_batch_docs {
                        0 => wrote.deleted.min(1),
                        n => wrote.deleted / n + i64::from(wrote.deleted % n != 0),
                    }
                } else {
                    wrote.deleted
                };
                (yields, extra, input)
            }
            _ => return None,
        };
        // An `_id` read below the write (IDHACK) keeps no work counts.
        if matches!(input.as_ref(), Node::IdHack(_)) {
            return None;
        }
        let read = self.read.as_ref()?;
        let mut child = read.stats.clone();
        yielded(
            &mut child,
            Yields {
                saved: writes,
                restored: writes,
            },
        );
        let advanced = i64::from(wrote.returned);
        let cached = self.tried.as_ref().and_then(|t| t.cached.as_ref());
        let under = cached.map(|c| {
            let y = Yields {
                saved: writes,
                restored: writes,
            };
            let mut doc = cached_plan_doc(c, read, y, exec_stats_doc(input, &child));
            doc.remove("isCached");
            doc
        });
        let stats = Stats {
            n_returned: advanced,
            extra,
            children: vec![child],
            work: Some(work_counts(
                self.tried.as_ref().map_or(read.works, |t| t.works),
                advanced,
                true,
                advanced == 0,
                &Tally::default(),
                Yields::default(),
                millis.max(read.millis),
            )),
            ..Default::default()
        };
        let mut out = exec_stats_doc(&self.plan, &stats);
        if let Some(under) = under {
            out.insert("inputStage", under);
        }
        Some(out)
    }
}

/// Every stage of `stats` went through `y`.
pub(crate) fn yielded(stats: &mut Stats, y: Yields) {
    if let Some(w) = stats.work.as_mut() {
        w.saved = y.saved;
        w.restored = y.restored;
    }
    for c in &mut stats.children {
        yielded(c, y);
    }
}

/// The stages' clock now: a write's start, for its stage's time.
pub(crate) fn clock_ms() -> i64 {
    coarse_ms()
}

/// Whether `filter` runs an `$expr`: one at its top, or in an `$and`, `$or`
/// or `$nor`. Not when a field's predicate holds one too (`{v: {$elemMatch:
/// {$expr: true}}}`), which mongod refuses: that filter is run as it is
/// written, which refuses it, where the plan's may have left it out.
pub(super) fn runs_expr(filter: &Document) -> bool {
    fn misplaced(filter: &Document) -> bool {
        filter.iter().any(|(k, v)| match (k.as_str(), v) {
            ("$and" | "$or" | "$nor", Bson::Array(parts)) => {
                parts.iter().filter_map(Bson::as_document).any(misplaced)
            }
            _ if k.starts_with('$') => false,
            (_, Bson::Document(pred)) => holds_operator(pred, &["$expr"]),
            _ => false,
        })
    }
    fn placed(filter: &Document) -> bool {
        filter.iter().any(|(k, v)| match (k.as_str(), v) {
            ("$expr", _) => true,
            ("$and" | "$or" | "$nor", Bson::Array(parts)) => {
                parts.iter().filter_map(Bson::as_document).any(placed)
            }
            _ => false,
        })
    }
    placed(filter) && !misplaced(filter)
}

/// Whether one of `names` is a key of `filter`, at any depth.
fn holds_operator(filter: &Document, names: &[&str]) -> bool {
    fn walk(v: &Bson, names: &[&str]) -> bool {
        match v {
            Bson::Document(d) => holds_operator(d, names),
            Bson::Array(a) => a.iter().any(|v| walk(v, names)),
            _ => false,
        }
    }
    filter
        .iter()
        .any(|(k, v)| names.contains(&k.as_str()) || walk(v, names))
}

/// `filter` with each clause that holds an `$expr` after its siblings, in an
/// `$and` too: what the matches are found with before a plan is chosen, so
/// that the `$expr` is run only on documents the other clauses match. mongod
/// runs it in the plan's order, and answers where no document the plan
/// reads fails it (measured 8.2.11, 2026-12-01, RM-936).
pub(crate) fn expr_last(filter: &Document) -> std::borrow::Cow<'_, Document> {
    fn ordered(filter: &Document) -> Document {
        let mut clauses: Vec<(String, Bson)> = filter
            .iter()
            .map(|(k, v)| match v {
                Bson::Array(parts) if k == "$and" => {
                    let mut parts: Vec<Bson> = parts
                        .iter()
                        .map(|p| match p {
                            Bson::Document(d) => Bson::Document(ordered(d)),
                            other => other.clone(),
                        })
                        .collect();
                    parts.sort_by_key(|p| p.as_document().is_some_and(runs_expr));
                    (k.clone(), Bson::Array(parts))
                }
                _ => (k.clone(), v.clone()),
            })
            .collect();
        clauses.sort_by_key(|(k, v)| runs_expr(&doc! { k.clone(): v.clone() }));
        clauses.into_iter().collect()
    }
    if runs_expr(filter) {
        std::borrow::Cow::Owned(ordered(filter))
    } else {
        std::borrow::Cow::Borrowed(filter)
    }
}

/// What a plan's topmost FETCH runs for the command's filter `command`,
/// which holds an `$expr`: the FETCH's own filter (`own`), in the order the
/// plan has it, as mongod runs it. An `$expr` comes before a predicate the
/// index does not decide, and is run on documents that predicate leaves out
/// (measured 8.2.11, 2026-12-01). The command's other clauses follow: the
/// plan's filter leaves out what the bounds decided, and a document may have
/// changed since its entry was read. A clause with an `$expr` or a
/// `$sampleRate` is not run twice: one that draws a random number would
/// draw two.
fn in_plan_order(own: Option<&Document>, command: &Document) -> Document {
    let mut parts: Vec<Bson> = own.cloned().map(Bson::Document).into_iter().collect();
    let rest: Document = command
        .iter()
        .filter(|(k, v)| !holds_operator(&doc! { *k: (*v).clone() }, &["$expr", "$sampleRate"]))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !rest.is_empty() {
        parts.push(Bson::Document(rest));
    }
    if parts.is_empty() {
        return Document::new();
    }
    doc! { "$and": parts }
}

/// Drop the topmost filter of a plan whose command filter is empty.
fn clear_top_filter(stage: &mut Stage) {
    match stage {
        Stage::Fetch { filter, .. } => *filter = None,
        Stage::Coll(scan) => scan.filter = None,
        _ => {}
    }
}

/// The key a document was found at, as mongod's `returnKey` and `{$meta:
/// "indexKey"}` give it: each field of the index and its value in that
/// entry, the value as the document holds it (an empty array's key is
/// `undefined`). A string under the index's collation is its collation key,
/// as mongod gives it.
fn key_document(entry: &EntryKey, blob: &[u8]) -> Result<Document, StorageError> {
    let doc = secantus_core::bsondoc::from_bytes(blob).map_err(undecodable)?;
    let meta = &entry.meta;
    let mut out = Document::new();
    let mut keyed = entry_values(meta, &doc, &entry.parts, |_| true).map(Vec::into_iter);
    for field in &meta.fields {
        let found = keyed.as_mut().and_then(Iterator::next);
        let value = match (found, &meta.collation) {
            (Some(Bson::String(s)), Some(c)) => Bson::String(
                String::from_utf8_lossy(&secantus_core::collation::sort_key(&s, c)).into_owned(),
            ),
            (Some(v), _) => v,
            (None, _) => Bson::Null,
        };
        out.insert(field.clone(), value);
    }
    Ok(out)
}

#[cfg(test)]
mod capped_position_tests {
    use super::*;
    use crate::storage::UpdateOutcome;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// A capped collection of documents 1 to 600, whose second read finds
    /// the first 300 deleted since the scan last looked.
    struct Truncated {
        rows: Mutex<BTreeMap<i64, Vec<u8>>>,
        reads: Mutex<usize>,
    }

    impl Truncated {
        fn new() -> Truncated {
            let row = |i: i64| (i, bson::to_vec(&doc! { "_id": i }).expect("encodable"));
            Truncated {
                rows: Mutex::new((1..=600).map(row).collect()),
                reads: Mutex::new(0),
            }
        }
    }

    impl Storage for Truncated {
        fn collection_is_capped(&self, _: &str, _: &str) -> Result<bool, StorageError> {
            Ok(true)
        }
        fn records_after(
            &self,
            _: &str,
            _: &str,
            after: Option<RecordId>,
            max: usize,
            _backward: bool,
        ) -> Result<Option<crate::storage::Records>, StorageError> {
            let mut reads = self.reads.lock().unwrap();
            *reads += 1;
            let mut rows = self.rows.lock().unwrap();
            if *reads == 2 {
                rows.retain(|at, _| *at > 300);
            }
            let from = after.and_then(|a| a.as_long()).unwrap_or(0) + 1;
            let found = rows.range(from..).take(max);
            Ok(Some(
                found
                    .map(|(at, b)| (RecordId::Long(*at), b.clone()))
                    .collect(),
            ))
        }
        fn records_by_id(
            &self,
            _: &str,
            _: &str,
            rids: &[RecordId],
        ) -> Result<Option<Vec<Option<Vec<u8>>>>, StorageError> {
            let rows = self.rows.lock().unwrap();
            let get = |r: &RecordId| rows.get(&r.as_long()?).cloned();
            Ok(Some(rids.iter().map(get).collect()))
        }
        fn find(
            &self,
            _: &str,
            _: &str,
            _: &Document,
            _: Option<&Document>,
            _: Option<crate::storage::RawHint<'_>>,
        ) -> Result<Vec<Vec<u8>>, StorageError> {
            unreachable!("the stream reads records")
        }
        fn insert(
            &self,
            _: &str,
            _: &str,
            _: Vec<Vec<u8>>,
            _: bool,
        ) -> Result<(usize, Vec<Document>), StorageError> {
            unreachable!("the stream reads records")
        }
        fn update_matching(
            &self,
            _: &str,
            _: &str,
            _: &Document,
            _: &Document,
            _: bool,
            _: bool,
        ) -> Result<UpdateOutcome, StorageError> {
            unreachable!("the stream reads records")
        }
        fn delete_matching(
            &self,
            _: &str,
            _: &str,
            _: &Document,
            _: usize,
        ) -> Result<usize, StorageError> {
            unreachable!("the stream reads records")
        }
        fn count_matching(&self, _: &str, _: &str, _: &Document) -> Result<usize, StorageError> {
            unreachable!("the stream reads records")
        }
    }

    fn scan() -> Stream {
        let plan = Node::CollScan {
            filter: None,
            backward: false,
            range: None,
            oplog: None,
        };
        Stream::of_plan(&plan, "db", "c", &Document::new(), &Vars::new())
            .expect("no error")
            .expect("a collection scan streams")
    }

    fn lost_at(result: Result<Batch, StorageError>) -> Option<String> {
        match result {
            Err(StorageError::WriteError {
                code: 136, errmsg, ..
            }) => Some(errmsg),
            _ => None,
        }
    }

    /// Deleted after the `getMore` found its position there, and before it
    /// read on.
    #[test]
    fn a_position_lost_as_a_batch_reads_on_is_found() {
        let store = Truncated::new();
        let mut stream = scan();
        let first = stream.next_batch(&store, 2, usize::MAX).expect("a batch");
        assert_eq!(first.docs.len(), 2);
        let why = lost_at(stream.next_batch(&store, 2, usize::MAX));
        assert!(why.is_some_and(|w| w.ends_with("RecordId(2)")));
    }

    /// Deleted between two reads of the store that fill one batch.
    #[test]
    fn a_position_lost_within_a_batch_is_found() {
        let store = Truncated::new();
        let why = lost_at(scan().next_batch(&store, 0, usize::MAX));
        assert!(why.is_some_and(|w| w.ends_with(&format!("RecordId({CHUNK})"))));
    }

    /// A write may have deleted the document its scan stopped at.
    #[test]
    fn a_write_reads_on_past_what_it_deleted() {
        let store = Truncated::new();
        let mut stream = scan();
        stream.for_write(Vec::new(), false);
        let mut read = 0;
        loop {
            let (batch, error) = stream.pull_for_write(&store, 0, usize::MAX, false);
            assert!(error.is_none());
            let batch = batch.expect("a batch");
            read += batch.docs.len();
            if batch.exhausted {
                break;
            }
        }
        assert_eq!(read, CHUNK + 300);
    }
}

#[cfg(test)]
mod sbe_pings_tests {
    use super::super::node::OplogScan;
    use super::*;

    fn scan() -> Node {
        Node::CollScan {
            filter: None,
            backward: false,
            oplog: None,
            range: None,
        }
    }

    fn read(docs: i64, n_returned: i64) -> Stats {
        Stats {
            docs,
            n_returned,
            ..Default::default()
        }
    }

    fn above(n_returned: i64, child: Stats) -> Stats {
        Stats {
            n_returned,
            children: vec![child],
            ..Default::default()
        }
    }

    /// `ScanStage::getNext` pings once for each document it reads and once
    /// for the call that finds its end (r8.2.11 `scan.cpp`).
    #[test]
    fn a_scan_pings_for_each_document_and_its_end() {
        assert_eq!(sbe_works(&scan(), &read(3, 3), false, true), Some(3));
        assert_eq!(sbe_works(&scan(), &read(3, 3), true, true), Some(4));
        assert_eq!(sbe_works(&scan(), &read(0, 0), true, true), Some(1));
    }

    /// The sort drains its input when it opens, so finds its end, and pings
    /// once for each document it returns and once at its own end.
    #[test]
    fn a_sort_pings_its_input_whole_and_each_document_out() {
        let sort = Node::Sort {
            pattern: doc! { "y": 1 },
            limit: None,
            on_keys: false,
            keeps_metadata: false,
            input: Box::new(scan()),
        };
        let stats = above(3, read(3, 3));
        // Worked, with one document returned: the input was read to its end.
        assert_eq!(
            sbe_works(&sort, &above(1, read(3, 3)), false, true),
            Some(3 + 1 + 1)
        );
        assert_eq!(sbe_works(&sort, &stats, true, true), Some(4 + 3 + 1));
    }

    /// `LimitSkipStage::getNext` returns its end without calling its input
    /// once it has returned its limit: the scan below finds no end.
    #[test]
    fn a_limit_that_was_reached_finds_no_end_of_its_input() {
        let limit = Node::Limit(3, Box::new(scan()));
        assert_eq!(
            sbe_works(&limit, &above(3, read(3, 3)), true, true),
            Some(3)
        );
        assert_eq!(
            sbe_works(&limit, &above(2, read(2, 2)), true, true),
            Some(3)
        );
    }

    /// Plans of stages this does not model have no count.
    #[test]
    fn a_plan_it_does_not_model_has_no_count() {
        let or = Node::Or(vec![scan()]);
        assert_eq!(sbe_works(&or, &read(0, 0), true, true), None);
        let oplog = Node::CollScan {
            filter: None,
            backward: false,
            oplog: Some(OplogScan::default()),
            range: None,
        };
        assert_eq!(sbe_works(&oplog, &read(0, 0), true, true), None);
    }

    #[test]
    fn bounds_of_one_interval_are_read_by_one_seek() {
        use super::super::bounds::Interval;
        let point = || vec![Interval::point(Bson::Int32(1))];
        let range = || {
            vec![Interval {
                lo: Bson::Int32(1),
                lo_incl: true,
                hi: Bson::Int32(9),
                hi_incl: false,
                lo_min: false,
            }]
        };
        let all = || vec![Interval::all()];
        assert!(one_interval(&[range()]));
        assert!(one_interval(&[point(), range(), all()]));
        assert!(one_interval(&[point(), point(), all()]));
        assert!(!one_interval(&[range(), range()]));
        assert!(!one_interval(&[range(), point()]));
        assert!(!one_interval(&[vec![
            Interval::point(Bson::Int32(1)),
            Interval::point(Bson::Int32(3))
        ]]));
    }
}
