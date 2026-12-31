//! The counters of a collection and of the server.

use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

/// A counter that only grows. The value is its place in a [`Tally`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counter {
    Inserts,
    Updates,
    Commits,
    Measurements,
    OpenedForMeta,
    ClosedForward,
    ClosedCount,
    ClosedSize,
    ClosedPressure,
    ClosedSchema,
    NotedBackward,
    NotedMemory,
    ClosedMemory,
    ClosedReopening,
    KeptLarge,
    Fetched,
    FetchFailed,
    Queried,
    QueryFailed,
    Reopened,
    Collision,
    Frozen,
    ValidatorFailed,
    FoundClosed,
    FoundFrozen,
    Unsorted,
    TooLargeInsert,
    TooLargeUpdate,
    Waits,
}

const COUNTERS: usize = Counter::Waits as usize + 1;

/// Where a reported number comes from.
#[derive(Clone, Copy)]
enum Source {
    Count(Counter),
    /// Held and noted buckets.
    Active,
    /// Measurements for each commit, whole part. Not there while nothing was committed.
    PerCommit,
    /// Never seen to move.
    Zero,
}

/// The reported names in the order in which they are reported.
const REPORTED: &[(&str, Source)] = {
    use Counter::*;
    use Source::*;
    &[
        ("numActiveBuckets", Active),
        ("numBucketInserts", Count(Inserts)),
        ("numBucketUpdates", Count(Updates)),
        ("numBucketsOpenedDueToMetadata", Count(OpenedForMeta)),
        ("numBucketsClosedDueToCount", Count(ClosedCount)),
        ("numBucketsClosedDueToSchemaChange", Count(ClosedSchema)),
        ("numBucketsClosedDueToSize", Count(ClosedSize)),
        ("numBucketsClosedDueToTimeForward", Count(ClosedForward)),
        ("numBucketsClosedDueToMemoryThreshold", Count(ClosedMemory)),
        ("numCommits", Count(Commits)),
        ("numWaits", Count(Waits)),
        ("numMeasurementsCommitted", Count(Measurements)),
        ("avgNumMeasurementsPerCommit", PerCommit),
        ("numBucketsClosedDueToReopening", Count(ClosedReopening)),
        ("numBucketsArchivedDueToMemoryThreshold", Count(NotedMemory)),
        ("numBucketsArchivedDueToTimeBackward", Count(NotedBackward)),
        ("numBucketsReopened", Count(Reopened)),
        ("numBucketsKeptOpenDueToLargeMeasurements", Count(KeptLarge)),
        ("numBucketsClosedDueToCachePressure", Count(ClosedPressure)),
        ("numBucketsFrozen", Count(Frozen)),
        ("numCompressedBucketsConvertedToUnsorted", Count(Unsorted)),
        ("numBucketsFetched", Count(Fetched)),
        ("numBucketsQueried", Count(Queried)),
        ("numBucketFetchesFailed", Count(FetchFailed)),
        ("numBucketQueriesFailed", Count(QueryFailed)),
        ("numBucketReopeningsFailedDueToEraMismatch", Zero),
        ("numBucketReopeningsFailedDueToMalformedIdField", Zero),
        (
            "numBucketReopeningsFailedDueToHashCollision",
            Count(Collision),
        ),
        (
            "numBucketReopeningsFailedDueToMarkedFrozen",
            Count(FoundFrozen),
        ),
        (
            "numBucketReopeningsFailedDueToValidator",
            Count(ValidatorFailed),
        ),
        (
            "numBucketReopeningsFailedDueToMarkedClosed",
            Count(FoundClosed),
        ),
        ("numBucketReopeningsFailedDueToMinMaxCalculation", Zero),
        ("numBucketReopeningsFailedDueToSchemaGeneration", Zero),
        ("numBucketReopeningsFailedDueToUncompressedTimeColumn", Zero),
        ("numBucketReopeningsFailedDueToCompressionFailure", Zero),
        ("numBucketReopeningsFailedDueToWriteConflict", Zero),
        ("numDuplicateBucketsReopened", Zero),
        ("numBucketDocumentsTooLargeInsert", Count(TooLargeInsert)),
        ("numBucketDocumentsTooLargeUpdate", Count(TooLargeUpdate)),
    ]
};

/// The running numbers of one collection, or of the whole server.
#[derive(Debug, Default)]
pub(super) struct Tally {
    counts: [AtomicI64; COUNTERS],
    /// Held and noted buckets.
    pub active: AtomicI64,
    /// Series with a held bucket.
    pub open: AtomicI64,
    /// Those of them that are idle.
    pub idle: AtomicI64,
    /// Bytes.
    pub memory: AtomicI64,
}

impl Tally {
    pub fn with_memory(bytes: i64) -> Tally {
        Tally {
            memory: AtomicI64::new(bytes),
            ..Tally::default()
        }
    }

    pub fn add(&self, counter: Counter, n: i64) {
        self.counts[counter as usize].fetch_add(n, Relaxed);
    }

    fn count(&self, counter: Counter) -> i64 {
        self.counts[counter as usize].load(Relaxed)
    }

    pub fn report(&self) -> Counters {
        let value = |from| match from {
            Source::Count(counter) => Some(self.count(counter)),
            Source::Active => Some(self.active.load(Relaxed)),
            Source::PerCommit => self
                .count(Counter::Measurements)
                .checked_div(self.count(Counter::Commits)),
            Source::Zero => Some(0),
        };
        let reported = |&(name, from)| Some((name, value(from)?));
        Counters {
            values: REPORTED.iter().filter_map(reported).collect(),
        }
    }
}

/// The reported numbers at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    values: Vec<(&'static str, i64)>,
}

impl Counters {
    pub fn get(&self, name: &str) -> Option<i64> {
        self.iter().find(|&(n, _)| n == name).map(|(_, v)| v)
    }

    /// Names and values in the order in which they are reported.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, i64)> + '_ {
        self.values.iter().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_there_once_and_the_average_is_cut() {
        let tally = Tally::default();
        assert_eq!(tally.report().get("avgNumMeasurementsPerCommit"), None);
        tally.add(Counter::Measurements, 8);
        tally.add(Counter::Commits, 3);
        let report = tally.report();
        assert_eq!(report.get("avgNumMeasurementsPerCommit"), Some(2));
        assert_eq!(report.get("numCommits"), Some(3));
        assert_eq!(report.get("nothing"), None);
        let mut names: Vec<_> = report.iter().map(|(name, _)| name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), REPORTED.len());
    }
}
