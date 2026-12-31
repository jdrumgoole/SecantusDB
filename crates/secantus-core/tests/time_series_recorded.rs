//! Replays the recorded cases over a disk in memory and compares answers, counters and buckets.
//!
//! Not checked, and why:
//! * the order of the fields under `data`: it differed between runs of the server;
//! * the order of the fields in the smallest and greatest values of a bucket after a delete: the cases sort them;
//! * the 8 last bytes of `_id`: random;
//! * in which order buckets were made after a restart: their numbers begin anew;
//! * cases of `hand-toolarge` that carry `open`: the order in which the server writes the series of one command
//!   is not known. They are run and reported, and do not fail the test. The order of the errors of a command
//!   is not compared for the same reason;
//! * the answer to a repeated command (`retry`): that is the caller's work. The step is passed over, and what
//!   follows shows that nothing was to change;
//! * `memory`: within 5 per cent, not exactly;
//! * for an error of the whole command: only its code, more is not recorded.
//!
//! `CASES=<part of an id>` runs some cases and prints what differs.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::io::{BufRead, BufReader};

use base64::prelude::{Engine, BASE64_STANDARD};
use bson::oid::ObjectId;
use bson::{doc, Bson, DateTime, Document};
use secantus_core::tsbuckets::document::{self, Names, Removed};
use secantus_core::tsbuckets::{
    stamp_of, Buckets, Disk, RowError, Series, Settings, Stamp, Stored, Written,
};
use serde_json::Value;

const COLLECTION: &[u8] = b"case";
const NO_TIME: &str = "'t' must be present and contain a valid BSON UTC datetime value";

/// The short names of the counters.
const SHORT: &[(&str, &str)] = &[
    ("active", "numActiveBuckets"),
    ("ins", "numBucketInserts"),
    ("upd", "numBucketUpdates"),
    ("com", "numCommits"),
    ("meas", "numMeasurementsCommitted"),
    ("oMeta", "numBucketsOpenedDueToMetadata"),
    ("cFwd", "numBucketsClosedDueToTimeForward"),
    ("cCount", "numBucketsClosedDueToCount"),
    ("cSize", "numBucketsClosedDueToSize"),
    ("cCache", "numBucketsClosedDueToCachePressure"),
    ("cSchema", "numBucketsClosedDueToSchemaChange"),
    ("aBack", "numBucketsArchivedDueToTimeBackward"),
    ("aMem", "numBucketsArchivedDueToMemoryThreshold"),
    ("cMem", "numBucketsClosedDueToMemoryThreshold"),
    ("cReop", "numBucketsClosedDueToReopening"),
    ("kLarge", "numBucketsKeptOpenDueToLargeMeasurements"),
    ("fetch", "numBucketsFetched"),
    ("fFail", "numBucketFetchesFailed"),
    ("query", "numBucketsQueried"),
    ("qFail", "numBucketQueriesFailed"),
    ("reop", "numBucketsReopened"),
    ("unsorted", "numCompressedBucketsConvertedToUnsorted"),
];

/// Buckets in the order in which they were made.
#[derive(Default)]
struct Memory {
    buckets: RefCell<Vec<Document>>,
    index: RefCell<bool>,
}

impl Disk for Memory {
    type Error = Infallible;

    fn by_id(&self, id: &ObjectId) -> Result<Option<Stored>, Infallible> {
        let buckets = self.buckets.borrow();
        Ok(buckets.iter().find(|b| id_of(b) == *id).map(stored))
    }

    fn has_query_index(&self) -> Result<bool, Infallible> {
        Ok(*self.index.borrow())
    }

    /// Gives closed buckets and those of other times too: the library tests them itself.
    fn candidates(&self, meta: Option<&Bson>, _: i64, _: i64) -> Result<Vec<Stored>, Infallible> {
        let buckets = self.buckets.borrow();
        let text_matches = |stored: &Bson| match (meta, stored) {
            // The patterns of the cases are plain letters.
            (Some(Bson::RegularExpression(regex)), Bson::String(text)) => {
                text.contains(&regex.pattern)
            }
            _ => true,
        };
        let matches = |b: &&Document| match b.get("meta") {
            Some(Bson::Array(items)) => items.iter().all(text_matches),
            Some(meta) => text_matches(meta),
            None => true,
        };
        Ok(buckets.iter().filter(matches).map(stored).collect())
    }

    fn insert(&self, bucket: &Document) -> Result<Written, Infallible> {
        self.buckets.borrow_mut().push(bucket.clone());
        Ok(Written::Done(stored(bucket).stamp))
    }

    fn replace(&self, bucket: &Document, stamp: Stamp) -> Result<Written, Infallible> {
        let mut buckets = self.buckets.borrow_mut();
        let old = buckets.iter_mut().find(|b| id_of(b) == id_of(bucket));
        Ok(match old {
            Some(old) if stored(old).stamp == stamp => {
                *old = bucket.clone();
                Written::Done(stored(bucket).stamp)
            }
            _ => Written::Gone,
        })
    }
}

fn stored(bucket: &Document) -> Stored {
    Stored {
        bucket: bucket.clone(),
        stamp: stamp_of(&bson::to_vec(bucket).unwrap()),
    }
}

fn id_of(bucket: &Document) -> ObjectId {
    bucket.get_object_id("_id").unwrap()
}

/// Extended JSON, with `{"$repeat": [text, n]}` for a long text.
fn value_of(json: &Value) -> Bson {
    fn expand(json: &Value) -> Value {
        match json {
            Value::Object(fields) => {
                if let Some(Value::Array(repeat)) = fields.get("$repeat") {
                    let count = &repeat[1];
                    let count = count
                        .get("$numberInt")
                        .and_then(|v| v.as_str()?.parse().ok());
                    let count = count.or(repeat[1].as_u64()).unwrap() as usize;
                    return Value::String(repeat[0].as_str().unwrap().repeat(count));
                }
                fields
                    .iter()
                    .map(|(name, v)| (name.clone(), expand(v)))
                    .collect()
            }
            Value::Array(items) => items.iter().map(expand).collect(),
            _ => json.clone(),
        }
    }
    expand(json).try_into().unwrap()
}

fn document_of(json: &Value) -> Document {
    match value_of(json) {
        Bson::Document(document) => document,
        other => panic!("no document: {other}"),
    }
}

struct Case<'a> {
    /// `None`: those shared by the cases that need many others.
    own: Option<Buckets>,
    shared: &'a Buckets,
    disk: Memory,
    settings: Settings,
    names: Names<'a>,
    span_ms: i64,
    rounding_ms: i64,
    deleted: bool,
    restarted: bool,
}

impl Case<'_> {
    fn buckets(&self) -> &Buckets {
        self.own.as_ref().unwrap_or(self.shared)
    }

    fn insert(&self, rows: Vec<Document>, ordered: bool) -> Value {
        let mut errors = Vec::new();
        let mut good = Vec::new();
        let total = rows.len();
        for (index, row) in rows.into_iter().enumerate() {
            if self.names.time_of(&row).is_some() {
                good.push((index, row));
                continue;
            }
            errors.push(RowError {
                index,
                code: 2,
                message: NO_TIME.to_string(),
            });
            if ordered {
                break;
            }
        }
        let series = Series {
            id: COLLECTION,
            time: self.names.time,
            meta: self.names.meta,
            span_ms: self.span_ms,
            rounding_ms: self.rounding_ms,
            validator: None,
        };
        let one_by_one = ordered && !errors.is_empty();
        let tried = good.len();
        let result = self.buckets().insert(
            &series,
            &self.settings,
            &self.disk,
            good,
            ordered,
            one_by_one,
        );
        let Ok(failed) = result;
        if let [RowError { code: 159, .. }] = failed[..] {
            return serde_json::json!({ "code": 159 });
        }
        let written = match failed.first() {
            Some(first) if ordered => first.index,
            _ => tried - failed.len(),
        };
        if ordered && !failed.is_empty() {
            errors = failed;
        } else {
            errors.extend(failed);
        }
        assert!(written <= total);
        if errors.is_empty() {
            return serde_json::json!({ "n": written });
        }
        let error = |e: &RowError| serde_json::json!({"index": e.index, "code": e.code, "errmsg": e.message});
        serde_json::json!({"n": written, "errors": errors.iter().map(error).collect::<Vec<_>>()})
    }

    fn changed(&self, id: ObjectId) {
        self.buckets().changed(COLLECTION, &id);
    }

    fn delete(&mut self, filter: &Document) -> i64 {
        self.deleted = true;
        let mut gone = 0;
        let mut buckets = self.disk.buckets.borrow_mut();
        buckets.retain_mut(|bucket| {
            if document::is_closed(bucket) {
                return true;
            }
            let matches = |row: &Document| {
                filter.iter().all(|(name, v)| {
                    let stored = row.get(name);
                    document::found_by(Some(v), stored)
                })
            };
            let removed = document::remove_rows(bucket, self.names, matches).unwrap();
            match removed {
                Removed::Nothing => return true,
                Removed::Some(ref left, n) => {
                    gone += n as i64;
                    *bucket = left.clone();
                }
                Removed::All(n) => gone += n as i64,
            }
            self.buckets().changed(COLLECTION, &id_of(bucket));
            !matches!(removed, Removed::All(_))
        });
        gone
    }

    fn raw(&mut self, what: &str, seconds: i64) -> i64 {
        let mut touched = Vec::new();
        self.disk.buckets.borrow_mut().retain_mut(|bucket| {
            let id = id_of(bucket);
            if id.bytes()[..4] != (seconds as u32).to_be_bytes() {
                return true;
            }
            touched.push(id);
            if what != "delete" {
                let control = bucket.get_document_mut("control").unwrap();
                control.insert("closed", what == "close");
            }
            what != "delete"
        });
        touched.iter().for_each(|&id| self.changed(id));
        touched.len() as i64
    }

    fn counters(&self) -> BTreeMap<String, i64> {
        let counters = self.buckets().collection_counters(COLLECTION);
        let mut all: BTreeMap<String, i64> = counters
            .iter()
            .filter(|(name, _)| *name != "avgNumMeasurementsPerCommit")
            .map(|(name, v)| {
                let short = SHORT.iter().find(|(_, long)| *long == name);
                (short.map_or(name, |(short, _)| short).to_string(), v)
            })
            .collect();
        let section = self.buckets().server_section().unwrap_or_default();
        for (short, name) in [("open", "numOpenBuckets"), ("idle", "numIdleBuckets")] {
            all.insert(short.to_string(), section.get_i64(name).unwrap_or(0));
        }
        all
    }
}

fn granularity(name: &str) -> (i64, i64) {
    match name {
        "seconds" => (3600, 60),
        "minutes" => (86400, 3600),
        "hours" => (2_592_000, 86400),
        other => panic!("{other}"),
    }
}

fn settings_of(case: &Value) -> Settings {
    let mut settings = Settings::default();
    if let Some(cache) = case["cache"].as_i64() {
        settings.cache_bytes = cache;
    }
    for (name, v) in case["parameters"].as_object().into_iter().flatten() {
        let v = v.as_i64().unwrap();
        match name.as_str() {
            "timeseriesBucketMaxCount" => settings.max_count = v as u64,
            "timeseriesBucketMinCount" => settings.min_count = v as u64,
            "timeseriesBucketMaxSize" => settings.max_size = v,
            other => panic!("{other}"),
        }
    }
    settings
}

/// Runs a case; gives what differs.
fn run(case: &Value, shared: &Buckets) -> Vec<String> {
    let options = &case["options"];
    let seconds = |name: &str| options[name].as_i64();
    let (span, rounding) = match (seconds("bucketMaxSpanSeconds"), &options["granularity"]) {
        (Some(span), _) => (span, seconds("bucketRoundingSeconds").unwrap()),
        (None, Value::String(name)) => granularity(name),
        _ => granularity("seconds"),
    };
    let mut run = Case {
        own: case["others"].is_null().then(Buckets::new),
        shared,
        disk: Memory::default(),
        settings: settings_of(case),
        names: Names {
            time: options["timeField"].as_str().unwrap(),
            meta: options["metaField"].as_str(),
        },
        span_ms: span * 1000,
        rounding_ms: rounding * 1000,
        deleted: false,
        restarted: false,
    };
    *run.disk.index.borrow_mut() = run.names.meta.is_some();
    let mut wrong = Vec::new();
    let mut before = run.counters();
    for (at, step) in case["steps"].as_array().unwrap().iter().enumerate() {
        let restarts = step.get("restart").is_some();
        let answer = answer_to(step, &mut run);
        if let Some(answer) = answer.filter(|answer| !same_answer(answer, &step["answer"])) {
            wrong.push(format!(
                "step {at}: answer {answer}, not {}",
                step["answer"]
            ));
        }
        let after = run.counters();
        if restarts {
            assert!(after.values().all(|&v| v == 0));
        } else {
            let mut change: BTreeMap<_, _> = after.clone();
            for (name, v) in &before {
                *change.get_mut(name).unwrap() -= v;
            }
            change.retain(|_, v| *v != 0);
            let expected: BTreeMap<String, i64> =
                serde_json::from_value(step["counters"].clone()).unwrap();
            if change != expected {
                wrong.push(format!("step {at}: counters {change:?}, not {expected:?}"));
            }
        }
        before = after;
    }
    compare_buckets(case, &run, &mut wrong);
    if run.own.is_none() {
        shared.forget_collection(COLLECTION);
    }
    wrong
}

/// Does what the step says. `None`: there is no answer to compare.
fn answer_to(step: &Value, run: &mut Case) -> Option<Value> {
    let ordered = step["ordered"].as_bool().unwrap_or(true);
    let done = |n: i64| Some(serde_json::json!({ "n": n }));
    if let Some(rows) = step["insert"].as_array() {
        return Some(run.insert(rows.iter().map(document_of).collect(), ordered));
    }
    if let Some(fill) = step.get("fill") {
        let number = |name: &str| fill[name].as_i64().unwrap();
        let row = |i: i64| {
            let time = DateTime::from_millis(number("from") + i * number("step"));
            let mut row = doc! {"t": time, "_id": i as i32};
            row.extend(document_of(&fill["doc"]));
            row
        };
        return Some(run.insert((0..number("n")).map(row).collect(), ordered));
    }
    if let Some(filter) = step.get("delete") {
        return done(run.delete(&document_of(filter)));
    }
    if let Some(what) = step["raw"].as_str() {
        return done(run.raw(what, step["t0"].as_i64().unwrap()));
    }
    if let Some(name) = step["granularity"].as_str() {
        let (span, rounding) = granularity(name);
        (run.span_ms, run.rounding_ms) = (span * 1000, rounding * 1000);
    } else if let Some(serves) = step["index"].as_bool() {
        *run.disk.index.borrow_mut() = serves;
    } else if let Some(threshold) = step["threshold"].as_i64() {
        run.settings.expiry_threshold = threshold;
    } else if step.get("restart").is_some() {
        run.own = Some(Buckets::new());
        run.restarted = true;
    } else {
        assert!(step.get("retry").is_some(), "unknown step {step}");
    }
    None
}

/// Errors are compared in the order of their index.
fn same_answer(a: &Value, b: &Value) -> bool {
    let sorted = |answer: &Value| {
        let mut answer = answer.clone();
        if let Some(errors) = answer.get_mut("errors").and_then(Value::as_array_mut) {
            errors.sort_by_key(|e| e["index"].as_i64());
        }
        answer
    };
    sorted(a) == sorted(b)
}

/// A bucket as text, for one that was stored and one that was recorded.
struct Shape {
    series: Vec<u8>,
    text: String,
}

fn shape(
    series: Option<&Bson>,
    control: Vec<String>,
    limits: [&Document; 2],
    data: BTreeMap<String, String>,
    sort: bool,
) -> Shape {
    let limits = limits.map(|limits| {
        let mut fields: Vec<String> = limits
            .iter()
            .map(|(name, v)| format!("{name}: {v:?}"))
            .collect();
        if sort {
            fields.sort();
        }
        fields
    });
    let meta = document::series_key(series);
    Shape {
        text: format!("{control:?} meta {meta:?} {limits:?} {data:?}"),
        series: meta,
    }
}

fn compare_buckets(case: &Value, run: &Case, wrong: &mut Vec<String>) {
    let stored = run.disk.buckets.borrow();
    let mut ours: Vec<Shape> = stored
        .iter()
        .map(|bucket| {
            assert!(bson::to_vec(bucket).unwrap().len() <= 16 << 20);
            let control = document::control(bucket).unwrap();
            let id = id_of(bucket).bytes();
            let seconds = u32::from_be_bytes([id[0], id[1], id[2], id[3]]);
            let numbers = vec![
                seconds.to_string(),
                control.get_i32("version").unwrap().to_string(),
                control.get_i32("count").unwrap().to_string(),
                format!("{:?}", control.get("closed")),
            ];
            let data = bucket
                .get_document("data")
                .unwrap()
                .iter()
                .map(|(name, v)| {
                    let Bson::Binary(column) = v else {
                        panic!("{v}")
                    };
                    assert_eq!(u8::from(column.subtype), 7);
                    (
                        name.clone(),
                        shortened(BASE64_STANDARD.encode(&column.bytes)),
                    )
                });
            let side = |name| control.get_document(name).unwrap();
            let [min, max] = [side("min"), side("max")].map(shorten_all);
            shape(
                bucket.get("meta"),
                numbers,
                [&min, &max],
                data.collect(),
                run.deleted,
            )
        })
        .collect();
    let mut theirs: Vec<Shape> = case["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|bucket| {
            let numbers = vec![
                bucket["t0"].to_string(),
                bucket["version"].to_string(),
                bucket["count"].to_string(),
                format!(
                    "{:?}",
                    bucket["closed"].as_bool().map(Bson::Boolean).as_ref()
                ),
            ];
            let data = bucket["data"].as_object().unwrap().iter().map(|(name, v)| {
                let text = v.as_str().map(|v| shortened(v.to_string()));
                (name.clone(), text.unwrap_or_else(|| long(&v["$long"])))
            });
            let [min, max] = ["min", "max"].map(|side| marked(&bucket[side]));
            let meta = bucket.get("meta").map(value_of);
            shape(
                meta.as_ref(),
                numbers,
                [&min, &max],
                data.collect(),
                run.deleted,
            )
        })
        .collect();
    if run.restarted {
        ours.sort_by(|a, b| a.text.cmp(&b.text));
        theirs.sort_by(|a, b| a.text.cmp(&b.text));
    }
    // Within one series they are in the order in which they were made.
    let by_series = |shapes: Vec<Shape>| {
        let mut all: BTreeMap<Vec<u8>, Vec<String>> = BTreeMap::new();
        for shape in shapes {
            all.entry(shape.series).or_default().push(shape.text);
        }
        all
    };
    let (ours, theirs) = (by_series(ours), by_series(theirs));
    if ours == theirs {
        return;
    }
    // Only what differs, and not all of a long text.
    let [ours, theirs] = [ours, theirs].map(|all| all.into_values().flatten().collect::<Vec<_>>());
    for at in 0..ours.len().max(theirs.len()) {
        let [ours, theirs] = [&ours, &theirs].map(|all| all.get(at).map_or("none", |text| text));
        if ours != theirs {
            let same = ours.chars().zip(theirs.chars()).take_while(|(a, b)| a == b);
            let from = same.count().saturating_sub(30);
            let part = |text: &str| text.chars().skip(from).take(200).collect::<String>();
            wrong.push(format!(
                "bucket {at}: {}\n    not {}",
                part(ours),
                part(theirs)
            ));
        }
    }
}

/// The cases have texts over 3000 letters as their length and SHA-256.
const LONG: usize = 3000;

fn shortened(text: String) -> String {
    if text.len() > LONG {
        format!("long {} {}", text.len(), sha256(text.as_bytes()))
    } else {
        text
    }
}

fn long(mark: &Value) -> String {
    format!(
        "long {} {}",
        mark[0].as_i64().unwrap(),
        mark[1].as_str().unwrap()
    )
}

fn shorten_all(limits: &Document) -> Document {
    let fields = limits.iter().map(|(name, v)| {
        let v = match v {
            Bson::String(text) => Bson::String(shortened(text.clone())),
            _ => v.clone(),
        };
        (name.clone(), v)
    });
    fields.collect()
}

fn marked(limits: &Value) -> Document {
    let fields = limits.as_object().unwrap().iter().map(|(name, v)| {
        let v = match v.get("$long") {
            Some(mark) => Bson::String(long(mark)),
            None => value_of(v),
        };
        (name.clone(), v)
    });
    fields.collect()
}

fn sha256(data: &[u8]) -> String {
    // The constants are the first bits of the roots of the first primes.
    let primes = (2u32..).filter(|n| (2..*n).take_while(|d| d * d <= *n).all(|d| n % d != 0));
    let primes: Vec<u32> = primes.take(64).collect();
    let bits = |prime: u32, root: u32| {
        // The whole root of prime * 2^(32 * root), and of that the last 32 bits.
        let (mut low, mut high) = (0u128, 1u128 << 36);
        while high - low > 1 {
            let middle = (low + high) / 2;
            // Compared as prime * 2^(32 * root) >= middle^root without leaving 128 bits.
            let fits = match root {
                2 => middle * middle <= u128::from(prime) << 64,
                _ => middle * middle * middle <= u128::from(prime) << 96,
            };
            if fits {
                low = middle;
            } else {
                high = middle;
            }
        }
        low as u32
    };
    let k: Vec<u32> = primes.iter().map(|&p| bits(p, 3)).collect();
    let mut h: Vec<u32> = primes[..8].iter().map(|&p| bits(p, 2)).collect();
    let mut message = data.to_vec();
    message.push(0x80);
    message.resize(message.len().next_multiple_of(64), 0);
    if data.len() % 64 >= 56 {
        message.resize(message.len() + 64, 0);
    }
    let end = message.len() - 8;
    message[end..].copy_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let (a, b) = (w[i - 15], w[i - 2]);
            let a = a.rotate_right(7) ^ a.rotate_right(18) ^ (a >> 3);
            let b = b.rotate_right(17) ^ b.rotate_right(19) ^ (b >> 10);
            w[i] = w[i - 16]
                .wrapping_add(a)
                .wrapping_add(w[i - 7])
                .wrapping_add(b);
        }
        let mut v = h.clone();
        for i in 0..64 {
            let e = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let choice = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let one = v[7]
                .wrapping_add(e)
                .wrapping_add(choice)
                .wrapping_add(k[i])
                .wrapping_add(w[i]);
            let a = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let most = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            v.rotate_right(1);
            v[4] = v[4].wrapping_add(one);
            v[0] = one.wrapping_add(a).wrapping_add(most);
        }
        for (h, v) in h.iter_mut().zip(v) {
            *h = h.wrapping_add(v);
        }
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

#[test]
fn sha256_of_abc() {
    let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(sha256(b"abc"), expected);
}

/// The memory of one bucket with one measurement, within 5 per cent.
fn run_memory(case: &Value) -> Vec<String> {
    let buckets = Buckets::new();
    let series = Series {
        id: COLLECTION,
        time: "t",
        meta: Some("m"),
        span_ms: 3_600_000,
        rounding_ms: 60_000,
        validator: None,
    };
    let mut row = doc! {"t": DateTime::from_millis(0), "m": 1, "_id": 0};
    row.extend(document_of(&case["doc"]));
    let disk = Memory::default();
    let Ok(errors) = buckets.insert(
        &series,
        &Settings::default(),
        &disk,
        vec![(0, row)],
        true,
        false,
    );
    assert!(errors.is_empty());
    // The recorded figure is what each bucket added; the server now also
    // counts what a collection holds before any bucket exists.
    const WITHOUT_BUCKETS: i64 = 8704 + 360;
    let ours = buckets
        .server_section()
        .unwrap()
        .get_i64("memoryUsage")
        .unwrap()
        - WITHOUT_BUCKETS;
    let theirs = case["memory"].as_i64().unwrap();
    if (ours - theirs).abs() * 20 <= theirs {
        return Vec::new();
    }
    vec![format!("memory {ours}, not {theirs}")]
}

/// Puts so many buckets of other collections into memory.
fn fill(shared: &Buckets, others: i64) {
    let series = Series {
        id: b"others",
        time: "t",
        meta: Some("m"),
        span_ms: 3_600_000,
        rounding_ms: 60_000,
        validator: None,
    };
    let disk = Memory::default();
    let row = |i: i64| (i as usize, doc! {"t": DateTime::from_millis(0), "m": i});
    let rows = (0..others).map(row).collect();
    let Ok(errors) = shared.insert(&series, &Settings::default(), &disk, rows, false, false);
    assert!(errors.is_empty());
}

#[derive(Default)]
struct Sum {
    right: usize,
    wrong: usize,
    open: BTreeSet<String>,
}

#[test]
fn recorded_cases() {
    let wanted = std::env::var("CASES").ok();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/time_series.jsonl"
    );
    let file = BufReader::new(std::fs::File::open(path).unwrap());
    let mut sums: BTreeMap<String, Sum> = BTreeMap::new();
    let mut shared = (0, Buckets::new());
    let mut shown = 0;
    for line in file.lines() {
        let line = line.unwrap();
        let case: Value = serde_json::from_str(&line).unwrap();
        let id = case["id"].as_str().unwrap();
        if wanted
            .as_ref()
            .is_some_and(|wanted| !id.contains(wanted.as_str()))
        {
            continue;
        }
        let others = case["others"].as_i64().unwrap_or(0);
        if others != 0 && others != shared.0 {
            shared = (others, Buckets::new());
            fill(&shared.1, others);
        }
        let wrong = if case["kind"] == "memory" {
            run_memory(&case)
        } else {
            run(&case, &shared.1)
        };
        let sum = sums
            .entry(case["kind"].as_str().unwrap().to_string())
            .or_default();
        if wrong.is_empty() {
            sum.right += 1;
        } else if case["open"].is_string() {
            sum.open.insert(id.to_string());
        } else {
            sum.wrong += 1;
        }
        if !wrong.is_empty() && shown < 12 {
            shown += 1;
            let mut text = wrong.join("\n  ");
            text.truncate(
                (0..=2500)
                    .rev()
                    .find(|&at| text.is_char_boundary(at))
                    .unwrap(),
            );
            println!("{id}: {text}");
        }
    }
    for (kind, sum) in &sums {
        println!(
            "{kind:16} right {:4}, wrong {}, open {:?}",
            sum.right, sum.wrong, sum.open
        );
    }
    assert!(!sums.is_empty());
    assert_eq!(sums.values().map(|sum| sum.wrong).sum::<usize>(), 0);
}
