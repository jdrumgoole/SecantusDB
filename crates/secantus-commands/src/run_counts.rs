//! More of what `serverStatus` counts as commands run: the reads by read
//! preference, the in-memory sorts, the writes that waited for more than one
//! member's acknowledgement, the retryable writes, the time-series writes
//! and the API versions clients asked for. Measured against mongod 8.2.11,
//! 2026-12-31.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::RwLock;
use std::time::Duration;

use bson::{doc, Bson, Document};

/// The modes, and a read preference with a tag set beside its mode.
const PREFERENCES: [&str; 6] = [
    "primary",
    "primaryPreferred",
    "secondary",
    "secondaryPreferred",
    "nearest",
    "tagged",
];

/// The versions a command can name: none, and `apiVersion: "1"`.
const VERSIONS: [&str; 2] = ["default", "1"];

#[derive(Default)]
pub struct RunCounts {
    /// On a primary, and on a secondary.
    reads: [[AtomicI64; PREFERENCES.len()]; 2],
    scan_and_order: AtomicI64,
    disk_use_false: AtomicI64,
    retryable_writes: AtomicI64,
    /// Change streams opened with `showExpandedEvents`.
    expanded_streams: AtomicI64,
    /// Change events split, and those too large to send.
    large_events: [AtomicI64; 2],
    /// The waits for a write concern, and their milliseconds.
    waits: [AtomicI64; 2],
    /// The writes under a stored default that this member alone cannot
    /// satisfy.
    unsatisfiable_defaults: AtomicI64,
    /// By application name, which of [`VERSIONS`] its connections asked for.
    api_versions: RwLock<BTreeMap<String, [bool; VERSIONS.len()]>>,
}

fn load(n: &AtomicI64) -> Bson {
    Bson::Int64(n.load(Relaxed))
}

impl RunCounts {
    /// A read ran, on this member while it was a primary or a secondary.
    pub(crate) fn read(&self, request: &Document, secondary: bool) {
        let preference = request.get_document("$readPreference").ok();
        let mode = preference
            .and_then(|p| p.get_str("mode").ok())
            .unwrap_or("primary");
        let counts = &self.reads[usize::from(secondary)];
        if let Some(i) = PREFERENCES.iter().position(|p| *p == mode) {
            counts[i].fetch_add(1, Relaxed);
        }
        // One empty tag set is any member: no tags at all.
        let tagged = preference
            .and_then(|p| p.get_array("tags").ok())
            .is_some_and(|tags| {
                let any = |t: &Bson| t.as_document().is_some_and(Document::is_empty);
                !tags.is_empty() && !(tags.len() == 1 && any(&tags[0]))
            });
        if tagged {
            counts[PREFERENCES.len() - 1].fetch_add(1, Relaxed);
        }
    }

    /// The operation's plan sorted in memory.
    pub(crate) fn sorted_in_memory(&self) {
        self.scan_and_order.fetch_add(1, Relaxed);
    }

    /// `request` parsed, and so counts for what it asks, however it ended.
    pub(crate) fn parsed(&self, name: &str, request: &Document) {
        // An explained `find` is not a run of one; an explained `aggregate`
        // counts as it parses.
        let asks = match name {
            "find" | "aggregate" => Some(request),
            "explain" => request
                .get_document("explain")
                .ok()
                .filter(|inner| inner.keys().next().is_some_and(|k| k == "aggregate")),
            _ => None,
        };
        if asks.is_some_and(|r| r.get("allowDiskUse") == Some(&Bson::Boolean(false))) {
            self.disk_use_false.fetch_add(1, Relaxed);
        }
        let writes = matches!(
            name,
            "insert" | "update" | "delete" | "findAndModify" | "findandmodify" | "bulkWrite"
        );
        if writes && request.contains_key("txnNumber") && !request.contains_key("autocommit") {
            self.retryable_writes.fetch_add(1, Relaxed);
        }
    }

    /// A write waited `took` for its write concern.
    pub(crate) fn waited(&self, took: Duration, unsatisfiable_default: bool) {
        self.waits[0].fetch_add(1, Relaxed);
        let millis = took.as_millis().min(i64::MAX as u128) as i64;
        self.waits[1].fetch_add(millis, Relaxed);
        if unsatisfiable_default {
            self.unsatisfiable_defaults.fetch_add(1, Relaxed);
        }
    }

    /// A command ran on a connection of the application `name`, which sent
    /// its metadata (`""` when that names none).
    pub(crate) fn api_version(&self, name: &str, versioned: bool) {
        let slot = usize::from(versioned);
        let known = |all: &BTreeMap<String, [bool; 2]>| all.get(name).is_some_and(|v| v[slot]);
        if known(&self.api_versions.read().unwrap_or_else(|e| e.into_inner())) {
            return;
        }
        let mut all = self.api_versions.write().unwrap_or_else(|e| e.into_inner());
        all.entry(name.to_string()).or_default()[slot] = true;
    }

    /// `readPreferenceCounters`. This server's own reads are not commands,
    /// so none is `internal`.
    pub(crate) fn read_preferences(&self) -> Document {
        let side = |counts: &[AtomicI64; PREFERENCES.len()]| -> Document {
            PREFERENCES
                .iter()
                .zip(counts)
                .map(|(name, n)| {
                    let both = doc! { "internal": 0_i64, "external": load(n) };
                    (name.to_string(), Bson::Document(both))
                })
                .collect()
        };
        doc! {
            "executedOnPrimary": side(&self.reads[0]),
            "executedOnSecondary": side(&self.reads[1]),
        }
    }

    /// `metrics.getLastError`. A wait here ends when the journal holds the
    /// write, or at once when no other member could acknowledge it: none
    /// runs into its `wtimeout`.
    pub(crate) fn get_last_error(&self) -> Document {
        doc! {
            "wtime": {
                "num": self.waits[0].load(Relaxed) as i32,
                "totalMillis": self.waits[1].load(Relaxed) as i32,
            },
            "wtimeouts": 0_i64,
            "default": { "unsatisfiable": load(&self.unsatisfiable_defaults), "wtimeouts": 0_i64 },
        }
    }

    pub(crate) fn scan_and_order(&self) -> Bson {
        load(&self.scan_and_order)
    }

    pub(crate) fn disk_use_false(&self) -> Bson {
        load(&self.disk_use_false)
    }

    pub(crate) fn retryable_writes(&self) -> Bson {
        load(&self.retryable_writes)
    }

    pub(crate) fn expanded_stream(&self) {
        self.expanded_streams.fetch_add(1, Relaxed);
    }

    pub(crate) fn split_event(&self) {
        self.large_events[0].fetch_add(1, Relaxed);
    }

    /// A change stream ended with `error`, counted when an event was too
    /// large to send.
    pub(crate) fn stream_failed(&self, error: &crate::CommandError) {
        if error.code == 10334 {
            self.large_events[1].fetch_add(1, Relaxed);
        }
    }

    /// `metrics.changeStreams`.
    pub(crate) fn change_streams(&self) -> Document {
        doc! {
            "largeEventsFailed": load(&self.large_events[1]),
            "largeEventsSplit": load(&self.large_events[0]),
            "showExpandedEvents": load(&self.expanded_streams),
        }
    }

    /// `metrics.apiVersions`.
    pub(crate) fn api_versions(&self) -> Document {
        let all = self.api_versions.read().unwrap_or_else(|e| e.into_inner());
        all.iter()
            .map(|(name, asked)| {
                let versions: Vec<Bson> = VERSIONS
                    .iter()
                    .zip(asked)
                    .filter(|(_, asked)| **asked)
                    .map(|(v, _)| Bson::from(*v))
                    .collect();
                (name.clone(), Bson::Array(versions))
            })
            .collect()
    }
}

/// Whether `name` waits for its write concern on a member of a replica set,
/// where the implicit default is `{w: "majority"}`: a `w` of 1 or 0, its own
/// or the stored default's, is met as the write ends.
pub(crate) fn waits_for_write_concern(
    name: &str,
    request: &Document,
    own: Option<&Document>,
    stored: impl FnOnce() -> Option<Document>,
) -> bool {
    let takes = matches!(
        name,
        "commitTransaction" | "abortTransaction" | "appendOplogNote"
    ) || (!request.contains_key("autocommit")
        && crate::takes_default_write_concern(name, request));
    let w = |wc: Option<&Document>| wc.and_then(|wc| wc.get("w")).cloned();
    takes
        && w(own)
            .or_else(|| w(stored().as_ref()))
            .as_ref()
            .and_then(crate::util::as_i64)
            .is_none_or(|w| w > 1)
}

/// The rows written to `config.transactions`.
static TRANSACTION_ROWS: AtomicI64 = AtomicI64::new(0);

pub(crate) fn wrote_transaction_row() {
    TRANSACTION_ROWS.fetch_add(1, Relaxed);
}

pub(crate) fn transaction_rows() -> Bson {
    load(&TRANSACTION_ROWS)
}

/// The writes of time-series collections: the statements by what they
/// match on, and the buckets they changed.
#[derive(Clone, Copy)]
pub(crate) enum TimeSeries {
    DirectDeleted,
    DirectUpdated,
    MeasurementDelete,
    MetaDelete,
    MetaUpdate,
}

static TIME_SERIES: [AtomicI64; 5] = [const { AtomicI64::new(0) }; 5];

pub(crate) fn time_series(what: TimeSeries) {
    TIME_SERIES[what as usize].fetch_add(1, Relaxed);
}

/// `metrics.timeseries`. An update of measurements is refused, here and on
/// mongod.
pub(crate) fn time_series_section() -> Document {
    let [direct_deleted, direct_updated, measurement_delete, meta_delete, meta_update] =
        [0, 1, 2, 3, 4].map(|i| load(&TIME_SERIES[i]));
    doc! {
        "directDeleted": direct_deleted,
        "directUpdated": direct_updated,
        "measurementDelete": measurement_delete,
        "measurementUpdate": 0_i64,
        "metaDelete": meta_delete,
        "metaUpdate": meta_update,
    }
}
