//! Per-stage memory accounting, as mongod 8.2 keeps it (RM-211).
//!
//! mongod gives every blocking aggregation stage a memory budget and does
//! one of two things when a stage goes over it: spill to disk, when the
//! command allows it (`allowDiskUse`, true by default since
//! `allowDiskUseByDefault`), or refuse with the stage's own error. Some
//! budgets cannot be met by spilling at all -- one accumulator's array, one
//! `$lookup` result, one `$facet` document -- and those always refuse. The
//! budgets this server keeps, every one 100 MiB on 8.2:
//!
//! | budget | mongod knob | over it |
//! | --- | --- | --- |
//! | a `$group`'s groups | `internalDocumentSourceGroupMaxMemoryBytes` | spill, or 292 |
//! | one `$push` / `$addToSet` / `$concatArrays` / `$setUnion` | `internalQueryMaxPushBytes`, `internalQueryMaxAddToSetBytes`, ... | 146 |
//! | a `$setWindowFields` partition's documents | `internalDocumentSourceSetWindowFieldsMaxMemoryBytes` | spill, or 5643011 |
//! | one `$firstN` / `$lastN` / `$maxN` / `$minN` / `$top` / `$bottom` (N) | `internalQueryTopNAccumulatorBytes` | 146 |
//! | one `$lookup` result | `internalLookupStageIntermediateDocumentMaxSizeBytes` | 4568 |
//! | one `$facet` document | `internalQueryFacetMaxOutputDocSizeBytes` | 4031700 |
//!
//! The sizes are mongod's own estimates, not the BSON size: a classic
//! `Value` is 16 bytes plus what it points to, a string 24 more for its
//! `RCString` header; an SBE value is a tag and a word (9 bytes) plus its
//! out-of-line body. They were read from mongod 8.2.1's source
//! (`Value::getApproximateSize`, `AccumulatorAddToSet`, `DocumentSourceFacet`,
//! `DocumentSourceLookUp`, `vm::ByteCode::addToArrayCapped`) and the two
//! constants the source cannot give -- a document's fixed overhead (104
//! bytes) and the `$addToSet` accumulator's own size (144 bytes) -- measured
//! against mongod 8.2.11 (2026-10-26) from the byte counts in its errors over
//! 1 MB and 500 kB strings. A document is sized as mongod sizes one read from
//! storage (its BSON and the fixed overhead); one the classic engine has
//! built up field by field is sized slightly differently there.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use bson::{Bson, Document};

/// Every budget above: 100 MiB.
pub const MAX_BYTES: usize = 104_857_600;

/// What mongod adds to a document's BSON size for its `Document` storage
/// (measured 8.2.11: a `{_id, s}` of 1,000,022 BSON bytes is 1,000,126).
pub const DOCUMENT_OVERHEAD: usize = 104;

/// What a document's metadata adds once `$sort` attaches its sort key,
/// beyond the key's own `Value`: `sizeof(MetadataHolder)` and the empty
/// fields `DocumentMetadataFields::getApproximateSize` counts. Measured on
/// mongod 8.2.1 (macOS arm64) and 8.2.12 (Linux x86-64 and arm64), which
/// agree: a document a `$rank` caches is its BSON + 104 + 255 + its key.
/// Windows mongod 8.2.11 counts 247 (RM-10036).
pub const SORT_KEY_METADATA: usize = LAYOUT.sort_key_metadata;

/// `sizeof(Value)` in the classic engine.
pub(crate) const VALUE: usize = 16;
/// `sizeof(RCString)`: refcount, size and vtable (measured: a classic
/// string `Value` of n bytes is n + 40).
const RC_STRING: usize = 24;
/// `sizeof(RCVector<Value>)`.
pub(crate) const RC_VECTOR: usize = 40;
/// `sizeof(RCDecimal)`.
const RC_DECIMAL: usize = 32;
/// The longest string a classic `Value` keeps inline.
const SHORT_STR: usize = 12;
/// An SBE value's tag and word.
pub(crate) const SBE_VALUE: usize = 9;
/// An SBE `Array` value before its elements: its tag, word and `value::Array`
/// (measured 8.2.12 from a compound `sortBy`'s least limit).
pub(crate) const SBE_ARRAY: usize = 33;
/// The longest string SBE keeps in the word (`StringSmall`).
pub(crate) const SBE_SMALL_STR: usize = 7;
/// What a classic accumulator starts at (`sizeof(*this)`; measured for
/// `$addToSet`, and used for the others, whose size the errors never show).
pub const ACCUMULATOR_BASE: usize = LAYOUT.add_to_set;
/// `sizeof(AccumulatorPush)` (and `$concatArrays`'s), measured the same way.
pub const PUSH_BASE: usize = LAYOUT.push;

/// The function sizes a mongod build counts that follow from how it was
/// built -- its standard library -- rather than from what the function
/// holds. One per mongod build, chosen by the target this server is built
/// for: each platform's mongod is the reference (Joe, 2026-11-07).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    /// A classic `$sum` / `$count` accumulator (`AccumulatorSum`).
    pub sum: usize,
    /// A removable window function's own size, before the values in its
    /// window: `$sum` and the functions sized as it is, `$avg`, `$push`,
    /// `$stdDevPop` / `$stdDevSamp`.
    pub removable: usize,
    pub removable_avg: usize,
    pub removable_push: usize,
    pub removable_std_dev: usize,
    /// `WindowFunctionMinMax` (`$min` / `$max`), before the values its
    /// multiset and its executor's queue hold (RM-404: macOS 8.2.1 112,
    /// from `maxFunctionMemoryUsageBytes` over windows of one to eleven
    /// documents; Linux 8.2.12 128, from the least budget of a `[-3, 3]`
    /// window, 852).
    pub removable_min_max: usize,
    /// `WindowFunctionState`, what every window function starts from: its
    /// virtual table, expression context and memory tracker. The other
    /// removable functions are that and their members (r8.2.11), each
    /// checked on Linux and Windows mongod 8.2.11 over a window that stayed
    /// empty (RM-10050): `$firstN` / `$lastN` a `std::vector` and `n`,
    /// `$median` a `boost::container::flat_multiset<double>` and its method,
    /// `$concatArrays` a `std::deque` and a count, `$top` / `$bottom` (N)
    /// a whole `AccumulatorTopBottomN`.
    pub window_function_state: usize,
    /// `sizeof(std::deque<T>)`.
    pub deque: usize,
    /// `WindowFunctionIntegral` (a removable `$integral`), before the points
    /// in its window, and `AccumulatorIntegral` (one with no lower end),
    /// which holds one: they differ by platform only in the `std::deque`
    /// of points the function keeps (libc++ 48 bytes, libstdc++ 80). RM-509:
    /// macOS 8.2.11's `maxFunctionMemoryUsageBytes` 272 and 368, which
    /// `sizeof` over r8.2.11's members reproduces with libc++'s deque.
    pub removable_integral: usize,
    pub integral: usize,
    /// `AccumulatorRank`, `AccumulatorDenseRank`,
    /// `AccumulatorDocumentNumber`.
    pub rank: usize,
    pub dense_rank: usize,
    pub document_number: usize,
    /// A classic `$firstN` / `$lastN` (`AccumulatorFirstLastN`), its
    /// `std::deque` the platform's; `$maxN` / `$minN`
    /// (`AccumulatorMinMaxN`), its `std::multiset`; `$top` / `$bottom` (N)
    /// (`AccumulatorTopBottomN`, one class for the four), its sort pattern,
    /// key generator and `std::multimap`. Each before the values it keeps
    /// (RM-502: macOS 8.2.11's `maxAccumulatorMemoryUsageBytes` over a group
    /// of none, one and three; Linux 8.2.12's `groupSpilledBytes` over 300
    /// groups of one 1000-byte string, CI 2026-11-13, which the libstdc++
    /// deque's 80 bytes and tree's 48 account for).
    pub first_last_n: usize,
    /// The `$firstN` / `$lastN` of a `$bucketAuto`, which orders its values
    /// by place: the platforms differ by a tree, not a deque (measured
    /// 8.2.12 from the least `internalQueryTopNAccumulatorBytes`, macOS and
    /// Linux, 2026-12-30).
    pub first_last_n_by_place: usize,
    pub min_max_n: usize,
    pub top_bottom_n: usize,
    /// The classic accumulators whose size is Linux's and macOS's alike and
    /// 32 bytes more in mongod's Windows build: `$avg`, `$min` / `$max`,
    /// `$first`, `$last` (and `$mergeObjects`), `$push` (and
    /// `$concatArrays`), `$addToSet` (and `$setUnion`), `$stdDevPop` /
    /// `$stdDevSamp`, `$median` / `$percentile` with their `TDigest`, and
    /// the window functions `$locf` and `$expMovingAvg`.
    pub avg: usize,
    pub min_max: usize,
    pub first: usize,
    pub last: usize,
    pub push: usize,
    pub add_to_set: usize,
    pub std_dev: usize,
    pub percentile: usize,
    pub locf: usize,
    pub exp_moving_avg: usize,
    /// `AccumulatorCovariance`, and `WindowFunctionCovariance` (one whose
    /// window drops documents): its state, a count and three running sums.
    pub covariance: usize,
    pub removable_covariance: usize,
    /// [`SORT_KEY_METADATA`].
    pub sort_key_metadata: usize,
    /// `sizeof(RCCodeWScope)`: a `RefCountable`, the code's `std::string`
    /// and the scope's `BSONObj`.
    pub code_w_scope: usize,
    /// The capacity a full `std::vector` grows to.
    pub vector_growth: fn(usize) -> usize,
}

/// A full vector's next capacity in libstdc++ and libc++: twice as much.
pub fn doubled(capacity: usize) -> usize {
    (2 * capacity).max(1)
}

/// A full vector's next capacity in the MSVC STL: half as much again
/// (mongod 8.2.11 for Windows: a `$median`'s buffer of 1 to 70 doubles has
/// room for 1, 2, 3, 4, 6, 9, 13, 19, 28, 42, 63, 94).
pub fn grown_by_half(capacity: usize) -> usize {
    (capacity + capacity / 2).max(capacity + 1)
}

/// libstdc++: Linux mongod 8.2.12, x86-64 and arm64 alike (2026-11-08,
/// RM-327), the exemplar CI measures.
pub(crate) const LIBSTDCXX: Layout = Layout {
    sum: 176,
    removable: 296,
    removable_avg: 304,
    removable_push: 160,
    removable_std_dev: 472,
    removable_min_max: 128,
    window_function_state: 80,
    deque: 80,
    removable_integral: 304,
    integral: 400,
    rank: 376,
    dense_rank: 368,
    document_number: 368,
    first_last_n: 200,
    first_last_n_by_place: 192,
    min_max_n: 168,
    top_bottom_n: 544,
    avg: 152,
    min_max: 104,
    first: 120,
    last: 112,
    push: 120,
    add_to_set: 144,
    std_dev: 128,
    percentile: 256,
    locf: 128,
    exp_moving_avg: 136,
    covariance: 568,
    removable_covariance: 472,
    sort_key_metadata: 255,
    code_w_scope: 64,
    vector_growth: doubled,
};

/// libc++ on arm64: macOS mongod 8.2.1 and 8.2.11, which agree (2026-11-10,
/// RM-403: `maxAccumulatorMemoryUsageBytes`, `maxFunctionMemoryUsageBytes`
/// over windows of one to 21 documents with and without `partitionBy`, and
/// the least budgets). A removable function's maximum there is its size
/// with one value more than its window holds -- the executor adds the
/// value entering before it removes the one leaving -- so `$sum` over
/// `[-5, 5]` peaks at 304 + 12 x 16. The other functions' sizes are
/// Linux's.
pub(crate) const LIBCXX_ARM64: Layout = Layout {
    sum: 184,
    removable: 304,
    removable_avg: 312,
    removable_push: 128,
    removable_std_dev: 488,
    removable_min_max: 112,
    // Not measured: Linux's, as `$push` (state and deque) shows it to be.
    window_function_state: 80,
    deque: 48,
    removable_integral: 272,
    integral: 368,
    rank: 344,
    dense_rank: 336,
    document_number: 336,
    first_last_n: 168,
    first_last_n_by_place: 168,
    min_max_n: 152,
    top_bottom_n: 472,
    avg: 152,
    min_max: 104,
    first: 120,
    last: 112,
    push: 120,
    add_to_set: 144,
    std_dev: 128,
    percentile: 256,
    locf: 128,
    exp_moving_avg: 136,
    covariance: 568,
    removable_covariance: 472,
    sort_key_metadata: 255,
    // Not measured: Linux's 64 less libc++'s smaller `std::string`.
    code_w_scope: 56,
    vector_growth: doubled,
};

/// The MSVC STL: mongod 8.2.11 for Windows x86-64 (Windows 11 build 26300,
/// 2026-12-17, RM-10036), each from `maxAccumulatorMemoryUsageBytes` or
/// `maxFunctionMemoryUsageBytes` over one document and twelve. An
/// accumulator is 32 bytes larger than Linux's, less what its library types
/// save: a `std::deque` is 40 bytes there (libstdc++ 80) and a
/// `std::multiset` or `std::multimap` 24 (48). A document's metadata is 8
/// bytes smaller.
pub(crate) const MSVC_X86_64: Layout = Layout {
    sum: 208,
    removable: 360,
    removable_avg: 368,
    removable_push: 152,
    removable_std_dev: 568,
    removable_min_max: 136,
    window_function_state: 112,
    deque: 40,
    removable_integral: 328,
    integral: 456,
    rank: 376,
    dense_rank: 368,
    document_number: 368,
    first_last_n: 192,
    // Not measured.
    first_last_n_by_place: 192,
    min_max_n: 176,
    top_bottom_n: 520,
    avg: 184,
    min_max: 136,
    first: 152,
    last: 144,
    push: 152,
    add_to_set: 176,
    std_dev: 160,
    percentile: 288,
    locf: 160,
    exp_moving_avg: 168,
    covariance: 728,
    removable_covariance: 600,
    sort_key_metadata: 247,
    code_w_scope: 64,
    vector_growth: grown_by_half,
};

/// The layout of the mongod build this server stands in for: macOS arm64's
/// where it is built for one, Windows' on Windows, Linux's everywhere else.
pub(crate) const LAYOUT: Layout = if crate::stl::LIBCXX {
    LIBCXX_ARM64
} else if crate::stl::MSVC {
    MSVC_X86_64
} else {
    LIBSTDCXX
};

/// Each budget, in bytes: mongod's runtime-settable knobs, 100 MiB unless
/// `setParameter` changed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    /// `internalDocumentSourceGroupMaxMemoryBytes`: a classic `$group`.
    pub group: usize,
    /// `internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill`:
    /// an SBE `$group`, settable at runtime and at startup (RM-612).
    pub sbe_group: usize,
    /// `internalQueryMaxPushBytes`
    pub push: usize,
    /// `internalQueryMaxAddToSetBytes`
    pub add_to_set: usize,
    /// `internalQueryTopNAccumulatorBytes`
    pub top_n: usize,
    /// `internalQueryMaxConcatArraysBytes`
    pub concat_arrays: usize,
    /// `internalQueryMaxSetUnionBytes`
    pub set_union: usize,
    /// `internalDocumentSourceSetWindowFieldsMaxMemoryBytes`
    pub window_fields: usize,
    /// `internalLookupStageIntermediateDocumentMaxSizeBytes`
    pub lookup: usize,
    /// `internalQueryFacetMaxOutputDocSizeBytes`
    pub facet: usize,
    /// `internalQueryMaxBlockingSortMemoryUsageBytes`: a blocking sort.
    pub sort: usize,
    /// `internalDocumentSourceBucketAutoMaxMemoryBytes`: `$bucketAuto`'s sort.
    pub bucket_auto: usize,
    /// `internalDocumentSourceGraphLookupMaxMemoryBytes`: what a
    /// `$graphLookup` has found for one document.
    pub graph: usize,
    /// `internalGraphLookupStageIntermediateDocumentMaxSizeBytes`: the array
    /// it makes of that.
    pub graph_document: usize,
    /// `internalQuerySpillingMinAvailableDiskSpaceBytes`: what a stage must
    /// find free on the disk to spill to it ([`room_to_spill`]).
    pub spill_room: usize,
}

impl Default for Budgets {
    fn default() -> Self {
        Budgets {
            group: MAX_BYTES,
            sbe_group: MAX_BYTES,
            push: MAX_BYTES,
            add_to_set: MAX_BYTES,
            top_n: MAX_BYTES,
            concat_arrays: MAX_BYTES,
            set_union: MAX_BYTES,
            window_fields: MAX_BYTES,
            lookup: MAX_BYTES,
            facet: MAX_BYTES,
            sort: MAX_BYTES,
            bucket_auto: MAX_BYTES,
            graph: MAX_BYTES,
            graph_document: MAX_BYTES,
            spill_room: SPILL_ROOM,
        }
    }
}

impl Budgets {
    /// The parameter names, each with the field it sets.
    pub const PARAMETERS: [&'static str; 15] = [
        "internalDocumentSourceGraphLookupMaxMemoryBytes",
        "internalGraphLookupStageIntermediateDocumentMaxSizeBytes",
        "internalQuerySpillingMinAvailableDiskSpaceBytes",
        "internalQueryMaxBlockingSortMemoryUsageBytes",
        "internalDocumentSourceBucketAutoMaxMemoryBytes",
        "internalDocumentSourceGroupMaxMemoryBytes",
        "internalQueryMaxPushBytes",
        "internalQueryMaxAddToSetBytes",
        "internalQueryTopNAccumulatorBytes",
        "internalQueryMaxConcatArraysBytes",
        "internalQueryMaxSetUnionBytes",
        "internalDocumentSourceSetWindowFieldsMaxMemoryBytes",
        "internalLookupStageIntermediateDocumentMaxSizeBytes",
        "internalQueryFacetMaxOutputDocSizeBytes",
        "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill",
    ];

    /// Set the budget the parameter `name` names; false for another name.
    pub fn set(&mut self, name: &str, bytes: usize) -> bool {
        let slot = match name {
            "internalDocumentSourceGroupMaxMemoryBytes" => &mut self.group,
            "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill" => {
                &mut self.sbe_group
            }
            "internalQueryMaxPushBytes" => &mut self.push,
            "internalQueryMaxAddToSetBytes" => &mut self.add_to_set,
            "internalQueryTopNAccumulatorBytes" => &mut self.top_n,
            "internalQueryMaxConcatArraysBytes" => &mut self.concat_arrays,
            "internalQueryMaxSetUnionBytes" => &mut self.set_union,
            "internalDocumentSourceSetWindowFieldsMaxMemoryBytes" => &mut self.window_fields,
            "internalLookupStageIntermediateDocumentMaxSizeBytes" => &mut self.lookup,
            "internalQueryFacetMaxOutputDocSizeBytes" => &mut self.facet,
            "internalQueryMaxBlockingSortMemoryUsageBytes" => &mut self.sort,
            "internalDocumentSourceBucketAutoMaxMemoryBytes" => &mut self.bucket_auto,
            "internalQuerySpillingMinAvailableDiskSpaceBytes" => &mut self.spill_room,
            "internalDocumentSourceGraphLookupMaxMemoryBytes" => &mut self.graph,
            "internalGraphLookupStageIntermediateDocumentMaxSizeBytes" => &mut self.graph_document,
            _ => return false,
        };
        *slot = bytes;
        true
    }
}

/// Restores the previous budgets when dropped.
pub struct BudgetScope(Budgets);

impl Drop for BudgetScope {
    fn drop(&mut self) {
        BUDGETS.with(|b| b.set(self.0));
    }
}

/// Run what follows under `budgets`.
pub fn with_budgets(budgets: Budgets) -> BudgetScope {
    BudgetScope(BUDGETS.with(|b| b.replace(budgets)))
}

/// The budgets in force.
pub fn budgets() -> Budgets {
    BUDGETS.with(Cell::get)
}

thread_local! {
    static BUDGETS: Cell<Budgets> = const { Cell::new(Budgets {
        group: MAX_BYTES,
        sbe_group: MAX_BYTES,
        push: MAX_BYTES,
        add_to_set: MAX_BYTES,
        top_n: MAX_BYTES,
        concat_arrays: MAX_BYTES,
        set_union: MAX_BYTES,
        window_fields: MAX_BYTES,
        lookup: MAX_BYTES,
        facet: MAX_BYTES,
        sort: MAX_BYTES,
        bucket_auto: MAX_BYTES,
        graph: MAX_BYTES,
            graph_document: MAX_BYTES,
            spill_room: SPILL_ROOM,
    }) };
    static ALLOW_DISK_USE: Cell<bool> = const { Cell::new(true) };
    static REPORT: RefCell<SpillReport> = RefCell::new(SpillReport::default());
    /// Whether a stage's own counters are kept: only while `explain` runs
    /// a stage to read them ([`captured`]), so a `$group` in a `$lookup`
    /// does not keep one record for every document it is run for.
    static STAGE_STATS: Cell<bool> = const { Cell::new(false) };
    static CURSOR_READ: RefCell<Option<CursorRead>> = const { RefCell::new(None) };
    static SPILL_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// What the operation running on this thread wrote to disk, for its
/// profile entry and slow-query line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SpillReport {
    pub used_disk: bool,
    /// A blocking sort ran (the profile's `hasSortStage`).
    pub has_sort_stage: bool,
    pub group_spills: i64,
    pub group_spilled_records: i64,
    pub group_spilled_bytes: i64,
    pub group_spilled_data_storage_size: i64,
    pub sort_spills: i64,
    pub sort_spilled_records: i64,
    pub sort_spilled_bytes: i64,
    pub sort_spilled_data_storage_size: i64,
    /// What the sorts counted, spilled or not (`sortTotalDataSizeBytes`).
    pub sort_total_data_size: i64,
    /// The keys the sorts sorted (mongod's `keysSorted`).
    pub keys_sorted: i64,
    /// The place of the row at which a sort that may not spill had more
    /// than it may hold.
    pub sort_refused_at: Option<i64>,
    /// A `$graphLookup`'s search went past its budget.
    pub graph_over: bool,
    /// What `$bucketAuto`'s sorter wrote.
    pub bucket_spills: i64,
    pub bucket_spilled_records: i64,
    pub bucket_spilled_bytes: i64,
    pub bucket_spilled_data_storage_size: i64,
    /// Each `$group` that finished, in the order they did (RM-328).
    pub groups: Vec<GroupStats>,
    /// Each `$setWindowFields` that finished, in the order they did.
    pub windows: Vec<WindowStats>,
}

/// What one `$group` counted, as mongod 8.2's `explain` lists it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GroupStats {
    /// Each accumulator's most memory over all its groups at once
    /// (`maxAccumulatorMemoryUsageBytes`), in the spec's order.
    pub max_accumulator_memory: Vec<(String, i64)>,
    /// The size of every document it returned (`totalOutputDataSizeBytes`).
    pub total_output_data_size: i64,
}

/// What one `$setWindowFields` counted, as mongod 8.2's `explain` lists it
/// for the `$_internalSetWindowFields` it runs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WindowStats {
    /// Each output's function at its largest (`maxFunctionMemoryUsageBytes`).
    pub max_function_memory: Vec<(String, i64)>,
    /// The stage's cache, functions and partition state at their largest
    /// together (`maxTotalMemoryUsageBytes`).
    pub max_total_memory: i64,
    pub spills: i64,
    pub spilled_records: i64,
    pub spilled_bytes: i64,
    pub spilled_data_storage_size: i64,
}

impl SpillReport {
    /// What `self` spilled beyond `before` (an earlier report of the same
    /// run, cut shorter).
    pub fn less(&self, before: &SpillReport) -> SpillReport {
        SpillReport {
            used_disk: self.used_disk && !before.used_disk,
            has_sort_stage: self.has_sort_stage,
            group_spills: self.group_spills - before.group_spills,
            group_spilled_records: self.group_spilled_records - before.group_spilled_records,
            group_spilled_bytes: self.group_spilled_bytes - before.group_spilled_bytes,
            group_spilled_data_storage_size: self.group_spilled_data_storage_size
                - before.group_spilled_data_storage_size,
            sort_spills: self.sort_spills - before.sort_spills,
            sort_spilled_records: self.sort_spilled_records - before.sort_spilled_records,
            sort_spilled_bytes: self.sort_spilled_bytes - before.sort_spilled_bytes,
            sort_spilled_data_storage_size: self.sort_spilled_data_storage_size
                - before.sort_spilled_data_storage_size,
            sort_total_data_size: self.sort_total_data_size - before.sort_total_data_size,
            keys_sorted: self.keys_sorted - before.keys_sorted,
            sort_refused_at: self.sort_refused_at,
            graph_over: self.graph_over && !before.graph_over,
            bucket_spills: self.bucket_spills - before.bucket_spills,
            bucket_spilled_records: self.bucket_spilled_records - before.bucket_spilled_records,
            bucket_spilled_bytes: self.bucket_spilled_bytes - before.bucket_spilled_bytes,
            bucket_spilled_data_storage_size: self.bucket_spilled_data_storage_size
                - before.bucket_spilled_data_storage_size,
            groups: self.groups[before.groups.len().min(self.groups.len())..].to_vec(),
            windows: self.windows[before.windows.len().min(self.windows.len())..].to_vec(),
        }
    }
}

/// One counter of `serverStatus`'s `metrics.query`, for the life of the
/// process.
pub struct Counter(std::sync::atomic::AtomicI64);

impl Counter {
    const fn new() -> Self {
        Counter(std::sync::atomic::AtomicI64::new(0))
    }

    fn add(&self, n: i64) {
        self.0.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn get(&self) -> i64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// `metrics.query.<stage>`'s four spill counters (`group`,
/// `setWindowFields`, `bucketAuto`).
pub struct SpillCounters {
    pub spills: Counter,
    pub spilled_records: Counter,
    pub spilled_bytes: Counter,
    pub spilled_data_storage_size: Counter,
}

impl SpillCounters {
    const fn new() -> Self {
        SpillCounters {
            spills: Counter::new(),
            spilled_records: Counter::new(),
            spilled_bytes: Counter::new(),
            spilled_data_storage_size: Counter::new(),
        }
    }

    fn add(&self, spills: i64, records: i64, bytes: i64, storage: i64) {
        self.spills.add(spills);
        self.spilled_records.add(records);
        self.spilled_bytes.add(bytes);
        self.spilled_data_storage_size.add(storage);
    }
}

/// `metrics.query.sort`.
pub struct SortCounters {
    pub spill_to_disk: Counter,
    pub spill_to_disk_bytes: Counter,
    pub total_bytes_sorted: Counter,
    pub total_keys_sorted: Counter,
}

pub static GROUP_METRICS: SpillCounters = SpillCounters::new();
pub static WINDOW_METRICS: SpillCounters = SpillCounters::new();
pub static BUCKET_AUTO_METRICS: SpillCounters = SpillCounters::new();
pub static SORT_METRICS: SortCounters = SortCounters {
    spill_to_disk: Counter::new(),
    spill_to_disk_bytes: Counter::new(),
    total_bytes_sorted: Counter::new(),
    total_keys_sorted: Counter::new(),
};

/// The operation's plan has a sort stage that counts no keys of its own
/// (`$_internalBoundedSort`): its profile entry and line say `hasSortStage`.
pub fn note_sort_stage() {
    REPORT.with(|r| r.borrow_mut().has_sort_stage = true);
}

thread_local! {
    /// Whether the statement running (of an `update`) sorted in memory.
    static STATEMENT_SORTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a sort ran since the last call: a statement of an `update`
/// reports its own.
pub fn take_statement_sort() -> bool {
    STATEMENT_SORTED.with(|s| s.replace(false))
}

/// A plan that has no sort stage after all (its collection does not exist).
pub fn forget_sort_stage() {
    REPORT.with(|r| r.borrow_mut().has_sort_stage = false);
}

/// A sort that ran: `keys` documents, `bytes` counted, in memory or not.
/// `metrics.query.sort` counts them when the operation ends
/// ([`count_sorted`]).
pub(crate) fn record_sort(keys: i64, bytes: i64) {
    STATEMENT_SORTED.with(|s| s.set(true));
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.has_sort_stage = true;
        r.sort_total_data_size += bytes;
        r.keys_sorted += keys;
    });
}

/// The operation ended: add its `keysSorted` and `sortTotalDataSizeBytes`
/// to `metrics.query.sort`, as mongod 8.2.11 does for each operation
/// (`curop_metrics.cpp`) -- each `getMore` of a cursor with what its plan
/// has sorted so far, so a sort is counted again at every one (RM-400).
pub fn count_sorted() {
    REPORT.with(|r| {
        let r = r.borrow();
        SORT_METRICS.total_keys_sorted.add(r.keys_sorted);
        SORT_METRICS.total_bytes_sorted.add(r.sort_total_data_size);
    });
}

/// Add what a cursor's earlier operations reported of its plan to this
/// operation's: mongod's every operation on a cursor reports its plan's
/// sort and group counts so far (RM-400).
pub fn add_report(earlier: &SpillReport) {
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.used_disk |= earlier.used_disk;
        r.has_sort_stage |= earlier.has_sort_stage;
        r.group_spills += earlier.group_spills;
        r.group_spilled_records += earlier.group_spilled_records;
        r.group_spilled_bytes += earlier.group_spilled_bytes;
        r.group_spilled_data_storage_size += earlier.group_spilled_data_storage_size;
    });
    add_sort_counts(earlier, 1);
}

/// A sorter's file writer wrote a file of `chunks` chunks and `storage`
/// bytes: `metrics.query.sort` counts it whatever stage it is for, a classic
/// `$group`'s spill too (measured 8.2.11, 2026-12-29).
pub(crate) fn count_sorter_file(chunks: i64, storage: i64) {
    if metered() {
        SORT_METRICS.spill_to_disk.add(chunks);
        SORT_METRICS.spill_to_disk_bytes.add(storage);
    }
}

/// A sort wrote a run (a spill, or a merge of runs) of `records`, as
/// `chunks` chunks of its file.
pub(crate) fn record_sort_spill(records: i64, bytes: i64, storage: i64, chunks: i64) {
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.used_disk = true;
        r.sort_spills += 1;
        r.sort_spilled_records += records;
        r.sort_spilled_bytes += bytes;
        r.sort_spilled_data_storage_size += storage;
    });
    count_sorter_file(chunks, storage);
}

/// `$bucketAuto`'s sorter wrote a run: counted as the stage's own, and its
/// chunks as every sorter's (mongod 8.2.11: `metrics.query.sort` counts
/// what the sorter's file writer writes, whichever stage it sorts for).
pub(crate) fn record_bucket_auto_spill(records: i64, bytes: i64, storage: i64, chunks: i64) {
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.used_disk = true;
        r.bucket_spills += 1;
        r.bucket_spilled_records += records;
        r.bucket_spilled_bytes += bytes;
        r.bucket_spilled_data_storage_size += storage;
    });
    if metered() {
        BUCKET_AUTO_METRICS.add(1, records, bytes, storage);
    }
    count_sorter_file(chunks, storage);
}

/// A `$graphLookup`'s search went past its budget, where mongod's writes
/// what it holds to disk.
pub fn note_graph_over() {
    REPORT.with(|r| r.borrow_mut().graph_over = true);
}

/// A sort that may not spill had more than it may hold at the row at `at`.
pub(crate) fn note_sort_refused(at: i64) {
    REPORT.with(|r| r.borrow_mut().sort_refused_at = Some(at));
}

/// `$setWindowFields` spilled its partition cache.
pub(crate) fn record_window_spill(records: i64, bytes: i64, storage: i64) {
    REPORT.with(|r| r.borrow_mut().used_disk = true);
    if metered() {
        WINDOW_METRICS.add(1, records, bytes, storage);
    }
}

/// Restores the previous `allowDiskUse` when dropped.
pub struct DiskUse(bool);

impl Drop for DiskUse {
    fn drop(&mut self) {
        ALLOW_DISK_USE.with(|a| a.set(self.0));
    }
}

/// Run what follows with the command's `allowDiskUse`.
pub fn allow_disk_use(allow: bool) -> DiskUse {
    DiskUse(ALLOW_DISK_USE.with(|a| a.replace(allow)))
}

/// Whether a stage that holds `held` bytes by its own count, `added` of them
/// just now, should write them out before its budget says so: the process
/// has a limit of its own and nears it, which the other operations it serves
/// share. mongod keeps to its stages' budgets alone and is stopped by its
/// host there; with enough operations at once those come to more than any
/// host has.
pub(crate) fn spill_for_memory(held: usize, added: usize) -> bool {
    /// How much is taken between two looks.
    const EVERY: usize = 1 << 20;
    held > crate::sorter::WORTH_SPILLING
        && held / EVERY != held.saturating_sub(added) / EVERY
        && disk_allowed()
        && crate::process_memory::short()
}

/// Whether a stage over its budget may spill.
pub fn disk_allowed() -> bool {
    ALLOW_DISK_USE.with(Cell::get)
}

/// Forget what an earlier operation on this thread spilled.
pub fn reset_report() {
    REPORT.with(|r| *r.borrow_mut() = SpillReport::default());
    CURSOR_READ.with(|c| c.borrow_mut().take());
}

/// A query-layer sort, spilled or not, read by the stages after it through
/// mongod's cursor stage (RM-326). mongod 8.2.11's cursor stage adds its
/// executor's summary to its own at every buffer it loads, and never resets
/// the sort's counts there, so the operation reports them once per load.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CursorRead {
    /// What the sort counted, once.
    pub sort: SpillReport,
    /// The size of each document the executor hands over, in order.
    pub sizes: Vec<usize>,
    /// The stage of the pipeline the cursor stage feeds.
    pub at: usize,
    /// The query layer took a `$limit` after the sort.
    pub limited: bool,
    /// For each stage from `at` on whose reads depend on its documents (a
    /// `$match`, an `$unwind`, a `$setWindowFields`), keyed by its place
    /// after `at`: how many documents of its input it had read when it gave
    /// each of its outputs -- one past its input when it looked for the
    /// end. mongod pulls a document at a time through them, so these are
    /// what the cursor stage must load for a batch (RM-326).
    pub reads: std::collections::BTreeMap<usize, Vec<usize>>,
}

pub(crate) fn note_cursor_read(read: CursorRead) {
    CURSOR_READ.with(|c| *c.borrow_mut() = Some(read));
}

/// Whether the stage at `index` of the pipeline running reads documents a
/// query-layer sort hands on, so its reads are kept (RM-326).
pub(crate) fn tracks_reads(index: usize) -> bool {
    CURSOR_READ.with(|c| c.borrow().as_ref().is_some_and(|read| index >= read.at))
}

/// Keep what the stage at `index` read for each of its outputs.
pub(crate) fn note_stage_reads(index: usize, reads: Vec<usize>) {
    CURSOR_READ.with(|c| {
        if let Some(read) = c.borrow_mut().as_mut().filter(|read| index >= read.at) {
            read.reads.insert(index - read.at, reads);
        }
    });
}

/// The query-layer sort of the pipeline just run, when it spilled.
pub fn take_cursor_read() -> Option<CursorRead> {
    CURSOR_READ.with(|c| c.borrow_mut().take())
}

/// Count `sort`'s counts `times` more in the operation's report.
pub fn add_sort_counts(sort: &SpillReport, times: i64) {
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.sort_spills += sort.sort_spills * times;
        r.sort_spilled_records += sort.sort_spilled_records * times;
        r.sort_spilled_bytes += sort.sort_spilled_bytes * times;
        r.sort_spilled_data_storage_size += sort.sort_spilled_data_storage_size * times;
        r.sort_total_data_size += sort.sort_total_data_size * times;
        r.keys_sorted += sort.keys_sorted * times;
    });
}

/// The keys and bytes this operation has sorted so far.
pub fn sorted_so_far() -> (i64, i64) {
    REPORT.with(|r| {
        let r = r.borrow();
        (r.keys_sorted, r.sort_total_data_size)
    })
}

/// Count once more what has been sorted since `before` ([`sorted_so_far`]):
/// mongod 8.2.11 counts the sorts of a `$facet`'s last facet twice when it
/// has two or more facets -- keys and bytes, whichever facet name comes
/// last as written (RM-1086).
pub fn count_sorted_since_again(before: (i64, i64)) {
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.keys_sorted += r.keys_sorted - before.0;
        r.sort_total_data_size += r.sort_total_data_size - before.1;
    });
}

/// What the operation has spilled so far.
pub fn report() -> SpillReport {
    REPORT.with(|r| r.borrow().clone())
}

/// Run `f` with a report of its own, and hand that back: what an explain
/// reports for one stage, kept out of the operation's own report.
pub fn captured<T>(f: impl FnOnce() -> T) -> (T, SpillReport) {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            STAGE_STATS.with(|s| s.set(self.0));
        }
    }
    let outer = REPORT.with(|r| std::mem::take(&mut *r.borrow_mut()));
    let _restore = Restore(STAGE_STATS.with(|s| s.replace(true)));
    let out = f();
    let inner = REPORT.with(|r| std::mem::replace(&mut *r.borrow_mut(), outer));
    (out, inner)
}

thread_local! {
    /// Whether what runs is a second run of an operation's stages
    /// ([`rehearsed`]).
    static REHEARSAL: Cell<bool> = const { Cell::new(false) };
}

/// Whether the server's own counters count what runs.
fn metered() -> bool {
    !REHEARSAL.with(Cell::get)
}

/// Run `f`, stages of the operation run again only to count the calls they
/// make: none of what they sort and spill is counted, for the operation or
/// for the server.
pub fn rehearsed<T>(f: impl FnOnce() -> T) -> T {
    rehearsal(f).0
}

/// [`rehearsed`], `f` being the next batch of a cursor whose earlier ones an
/// explain took a report of: a stage's own counts come with its last
/// document, and a report of a cursor is of all its batches.
pub fn rehearsed_on<T>(f: impl FnOnce() -> T) -> T {
    let (out, more) = rehearsal(f);
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.groups.extend(more.groups);
        r.windows.extend(more.windows);
        r.graph_over |= more.graph_over;
        if more.bucket_spills > r.bucket_spills {
            r.bucket_spills = more.bucket_spills;
            r.bucket_spilled_records = more.bucket_spilled_records;
            r.bucket_spilled_bytes = more.bucket_spilled_bytes;
            r.bucket_spilled_data_storage_size = more.bucket_spilled_data_storage_size;
        }
    });
    out
}

fn rehearsal<T>(f: impl FnOnce() -> T) -> (T, SpillReport) {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            REHEARSAL.with(|r| r.set(self.0));
        }
    }
    let _restore = Restore(REHEARSAL.with(|r| r.replace(true)));
    // A stage run apart from those after it holds more of each document than
    // it does in the pipeline: whether it may is the pipeline's to say.
    let _spills = allow_disk_use(true);
    captured(f)
}

/// Whether an explain is taking what the stages report ([`captured`]).
pub fn capturing() -> bool {
    STAGE_STATS.with(Cell::get)
}

/// A `$group` finished (RM-328).
pub(crate) fn record_group(stats: impl FnOnce() -> GroupStats) {
    if STAGE_STATS.with(Cell::get) {
        REPORT.with(|r| r.borrow_mut().groups.push(stats()));
    }
}

/// A `$setWindowFields` finished (RM-328).
pub(crate) fn record_window(stats: impl FnOnce() -> WindowStats) {
    if STAGE_STATS.with(Cell::get) {
        REPORT.with(|r| r.borrow_mut().windows.push(stats()));
    }
}

pub(crate) fn record_group_spill(records: i64, bytes: i64, storage: i64) {
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.used_disk = true;
        r.group_spills += 1;
        r.group_spilled_records += records;
        r.group_spilled_bytes += bytes;
        r.group_spilled_data_storage_size += storage;
    });
    if metered() {
        GROUP_METRICS.add(1, records, bytes, storage);
    }
}

/// What a bounded sort counted ([`crate::bounded_sort`]), until the
/// operation that ends it reports it.
#[derive(Default)]
pub(crate) struct BoundedSortCounts {
    /// The size of every document added, and how many were returned.
    pub bytes: i64,
    pub returned: i64,
    spills: i64,
    records: i64,
    spilled_bytes: i64,
    storage: i64,
    reported: bool,
}

impl BoundedSortCounts {
    pub(crate) fn spilled(&mut self, records: i64, written: crate::spill_file::Written) {
        self.spills += 1;
        self.records += records;
        self.spilled_bytes += written.bytes;
        self.storage += written.stored;
        SORT_METRICS.spill_to_disk.add(written.chunks);
        SORT_METRICS.spill_to_disk_bytes.add(written.stored);
    }
}

/// A bounded sort ran in this operation: that it used disk, once it has,
/// and when it is `over` its counts, once.
pub(crate) fn record_bounded_sort(counts: &mut BoundedSortCounts, over: bool) {
    REPORT.with(|r| {
        let mut r = r.borrow_mut();
        r.used_disk |= counts.spills > 0;
        if over && !std::mem::replace(&mut counts.reported, true) {
            r.sort_total_data_size += counts.bytes;
            r.keys_sorted += counts.returned;
            r.sort_spills += counts.spills;
            r.sort_spilled_records += counts.records;
            r.sort_spilled_bytes += counts.spilled_bytes;
            r.sort_spilled_data_storage_size += counts.storage;
        }
    });
}

/// A new spill file, which only this process's user can read: it holds the
/// documents of whoever ran the operation.
pub fn create_spill_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Send this thread's spill files to `dir`, or with `None` where they go by
/// default: the store's own directory
/// ([`crate::spill_table::SpillTables::directory`]), or the system's
/// temporary one for a store that has none.
pub fn set_spill_dir(dir: Option<PathBuf>) {
    SPILL_DIR.with(|d| *d.borrow_mut() = dir);
}

pub(crate) fn spill_dir() -> PathBuf {
    SPILL_DIR
        .with(|d| d.borrow().clone())
        .or_else(crate::spill_table::directory)
        .unwrap_or_else(std::env::temp_dir)
}

/// `internalQuerySpillingMinAvailableDiskSpaceBytes`'s default.
const SPILL_ROOM: usize = 500 << 20;

/// The bytes free for this process at a path, where they can be told.
type Free = fn(&std::path::Path) -> Option<u64>;

static FREE: std::sync::OnceLock<Free> = std::sync::OnceLock::new();

/// What this process may have on its host's disk, and what it has.
struct Share {
    most: u64,
    used: Box<dyn Fn() -> std::io::Result<u64> + Send + Sync>,
}

static SHARE: std::sync::OnceLock<Share> = std::sync::OnceLock::new();

/// How the space free on a disk is found, for [`room_to_spill`].
pub fn measure_disk(free: Free) {
    let _ = FREE.set(free);
}

/// Of this host's disk, this process may have `most` bytes, of which it has
/// what `used` says: that is all the disk there is to spill to. Once for a
/// process.
pub fn share_disk(most: u64, used: impl Fn() -> std::io::Result<u64> + Send + Sync + 'static) {
    let _ = SHARE.set(Share {
        most,
        used: Box::new(used),
    });
}

/// Whether [`share_disk`] was called.
pub(crate) fn disk_is_shared() -> bool {
    SHARE.get().is_some()
}

/// Whether a stage may spill, as mongod asks before each spill: 14031 when
/// the disk has less than [`Budgets::spill_room`] free (measured 8.2.11,
/// 2026-12-29: `find` sorts, and the `$sort`s, `$group`s,
/// `$setWindowFields`s and `$bucketAuto`s of the classic engine and the
/// `$group`s of the slot-based one, but not the latter's sort).
pub(crate) fn room_to_spill() -> Result<(), crate::fallback::Fallback> {
    let mut least = budgets().spill_room as u64;
    if least == 0 {
        return Ok(());
    }
    let dir = spill_dir();
    // It may not have been made yet.
    let at = dir.ancestors().find(|d| d.exists()).unwrap_or(&dir);
    let mut free = FREE.get().and_then(|free| free(at));
    if let Some(share) = SHARE.get() {
        // A share smaller than what is to stay free of a whole disk would
        // have room for no spill at all.
        least = least.min(share.most / 8);
        let unknown = |e: String| {
            crate::fallback::Fallback::mongo(1, format!("what is on the disk to spill to: {e}"))
        };
        let used = (share.used)().map_err(|e| unknown(e.to_string()))?;
        let coming = crate::spill_table::unwritten().map_err(unknown)?;
        let left = share.most.saturating_sub(used.saturating_add(coming));
        free = Some(free.map_or(left, |free| free.min(left)));
    }
    match free {
        Some(free) if free < least => Err(crate::fallback::Fallback::mongo(
            14031,
            format!(
                "Available space of {free} bytes is less than the required minimum of {least} bytes"
            ),
        )),
        _ => Ok(()),
    }
}

/// Between looks at what a spill leaves of this process's share of the disk.
const SPILLED_BETWEEN: u64 = 32 << 20;

/// What a spill has written, looked at as it grows: only where the disk is
/// shared ([`share_disk`]), since past its share the process is ended.
#[derive(Default)]
pub(crate) struct Spilling(i64);

impl Spilling {
    /// It has come to `written` bytes.
    pub(crate) fn at(&mut self, written: i64) -> Result<(), crate::fallback::Fallback> {
        let Some(share) = SHARE.get() else {
            return Ok(());
        };
        // Well inside what is to stay free ([`room_to_spill`]).
        if ((written - self.0) as u64) < SPILLED_BETWEEN.min(share.most / 32) {
            return Ok(());
        }
        self.0 = written;
        room_to_spill()
    }
}

/// The BSON size of an index key holding `values`: an object whose fields
/// have empty names, as mongod's index key data is.
pub fn index_key_len(values: &[Bson]) -> usize {
    5 + values.iter().map(|v| 2 + value_len(v)).sum::<usize>()
}

/// The BSON size of `doc`, without encoding it.
pub fn bson_len(doc: &Document) -> usize {
    5 + doc
        .iter()
        .map(|(k, v)| 2 + k.len() + value_len(v))
        .sum::<usize>()
}

pub(crate) fn array_len(items: &[Bson]) -> usize {
    5 + items
        .iter()
        .enumerate()
        .map(|(i, v)| 2 + digits(i) + value_len(v))
        .sum::<usize>()
}

fn digits(mut i: usize) -> usize {
    let mut n = 1;
    while i >= 10 {
        i /= 10;
        n += 1;
    }
    n
}

/// The bytes `v` takes as a BSON element's value.
pub(crate) fn value_len(v: &Bson) -> usize {
    match v {
        Bson::Double(_) | Bson::DateTime(_) | Bson::Timestamp(_) | Bson::Int64(_) => 8,
        Bson::String(s) | Bson::JavaScriptCode(s) | Bson::Symbol(s) => 5 + s.len(),
        Bson::Document(d) => bson_len(d),
        Bson::Array(a) => array_len(a),
        Bson::Binary(b) => {
            let old = u8::from(b.subtype) == 2;
            5 + b.bytes.len() + if old { 4 } else { 0 }
        }
        Bson::ObjectId(_) => 12,
        Bson::Boolean(_) => 1,
        Bson::RegularExpression(r) => r.pattern.len() + r.options.len() + 2,
        Bson::JavaScriptCodeWithScope(c) => 4 + 5 + c.code.len() + bson_len(&c.scope),
        Bson::Int32(_) => 4,
        Bson::Decimal128(_) => 16,
        // A DBPointer: a string namespace and an ObjectId.
        Bson::DbPointer(_) => 5 + 12 + 32,
        Bson::Null | Bson::Undefined | Bson::MinKey | Bson::MaxKey => 0,
    }
}

/// mongod's size of a document (`Document::getApproximateSize`), the hidden
/// fields that stand for its metadata left out.
pub fn document_size(doc: &Document) -> usize {
    let hidden: usize = doc
        .iter()
        .filter(|(name, _)| crate::docstore::is_metadata(name))
        .map(|(name, v)| element_len(name, v))
        .sum();
    bson_len(doc) - hidden + DOCUMENT_OVERHEAD
}

/// The bytes the top-level field `name` holding `v` takes in its document's
/// BSON (`BSONElement::size`).
pub fn element_len(name: &str, v: &Bson) -> usize {
    2 + name.len() + value_len(v)
}

/// mongod's size of a document the classic engine built field by field,
/// reserving room for its fields first (`MutableDocument(n)`), as a
/// `$group` builds each document it returns (`Document::getApproximateSize`;
/// measured on mongod 8.2.1, 2026-11-08, from `explain`'s
/// `totalOutputDataSizeBytes` over 1 to 14 fields of names 1 to 100 bytes
/// long, RM-328): its storage over an empty BSON object, the buffer
/// `DocumentStorage` allocated, and what each value holds beyond its own
/// `Value` ([`crate::docstore`]).
pub fn built_document_size(doc: &Document) -> usize {
    built_document_size_with(doc, |_, v| crate::docstore::held(v))
}

/// [`built_document_size`], `held` giving what each field's value holds
/// beyond its `Value` -- for a value an expression built rather than read.
pub fn built_document_size_with(doc: &Document, held: impl Fn(&str, &Bson) -> usize) -> usize {
    built_document_size_reserved(doc, doc.len(), held)
}

/// [`built_document_size_with`] for a document built with room for
/// `reserved` fields, of which those `doc` holds were set: an
/// `ExpressionObject` reserves one for each of its expressions and leaves
/// out one that evaluated to missing.
pub fn built_document_size_reserved(
    doc: &Document,
    reserved: usize,
    held: impl Fn(&str, &Bson) -> usize,
) -> usize {
    let mut s = crate::docstore::Stored::reserved(reserved);
    for (name, v) in doc {
        s.add_field(name, held(name, v));
    }
    s.approximate()
}

/// mongod's size of `doc` cut down to the top-level `fields` a stage and
/// the stages after it read (what its dependency analysis keeps).
pub fn fields_size(doc: &Document, fields: &std::collections::BTreeSet<String>) -> usize {
    5 + doc
        .iter()
        .filter(|(k, _)| fields.contains(k.as_str()) && !crate::docstore::is_metadata(k))
        .map(|(k, v)| 2 + k.len() + value_len(v))
        .sum::<usize>()
        + DOCUMENT_OVERHEAD
}

fn classic_string(len: usize) -> usize {
    if len <= SHORT_STR {
        VALUE
    } else {
        VALUE + RC_STRING + len
    }
}

/// The classic engine's size of a value (`Value::getApproximateSize`).
pub fn classic_size(v: &Bson) -> usize {
    if let Some(bytes) = crate::bsondoc::as_invalid_utf8(v) {
        // A string whose bytes are not UTF-8, in its carrier.
        return classic_string(bytes.len());
    }
    match v {
        Bson::String(s) | Bson::JavaScriptCode(s) | Bson::Symbol(s) => classic_string(s.len()),
        Bson::RegularExpression(r) => classic_string(r.pattern.len() + 1 + r.options.len()),
        Bson::Binary(b) => classic_string(b.bytes.len()),
        Bson::Document(d) => VALUE + document_size(d),
        Bson::Array(a) => VALUE + RC_VECTOR + a.iter().map(classic_size).sum::<usize>(),
        Bson::Decimal128(_) => VALUE + RC_DECIMAL,
        Bson::JavaScriptCodeWithScope(c) => {
            VALUE + LAYOUT.code_w_scope + c.code.len() + bson_len(&c.scope)
        }
        _ => VALUE,
    }
}

fn sbe_string(len: usize) -> usize {
    if len <= SBE_SMALL_STR {
        SBE_VALUE
    } else {
        SBE_VALUE + 4 + len + 1
    }
}

/// SBE's size of a value (`value::getApproximateSize`; measured 8.2.11: a
/// string of n bytes is n + 14, a document of n BSON bytes n + 9).
pub fn sbe_size(v: &Bson) -> usize {
    match v {
        Bson::String(s) | Bson::JavaScriptCode(s) | Bson::Symbol(s) => sbe_string(s.len()),
        Bson::Document(d) => SBE_VALUE + bson_len(d),
        Bson::Array(a) => SBE_VALUE + array_len(a),
        Bson::Binary(b) => SBE_VALUE + 4 + 1 + b.bytes.len(),
        Bson::ObjectId(_) => SBE_VALUE + 12,
        Bson::Decimal128(_) => SBE_VALUE + 16,
        Bson::RegularExpression(r) => SBE_VALUE + 4 + r.pattern.len() + r.options.len() + 2,
        Bson::JavaScriptCodeWithScope(_) => SBE_VALUE + value_len(v),
        _ => SBE_VALUE,
    }
}

/// The size of `v` in the engine the stage is running in.
pub fn engine_size(v: &Bson) -> usize {
    if crate::sbe::active() {
        sbe_size(v)
    } else {
        classic_size(v)
    }
}

/// One more document in a `$facet`'s output (`DocumentSourceFacet::doGetNext`):
/// refused (4031700) once the document being built passes 100 MiB.
pub fn facet_add(used: &mut usize, doc: &Document) -> Result<(), crate::fallback::Fallback> {
    *used += document_size(doc);
    facet_fits(*used)
}

/// Whether a `$facet`'s document of `used` bytes so far is let grow on.
pub fn facet_fits(used: usize) -> Result<(), crate::fallback::Fallback> {
    let max = budgets().facet;
    if used > max {
        return Err(crate::fallback::Fallback::mongo(
            4031700,
            format!(
                "document constructed by $facet is {used} bytes, which exceeds the limit of \
                 {max} bytes"
            ),
        ));
    }
    Ok(())
}

thread_local! {
    /// What the stages that make several documents of one may still make
    /// before the run is given up, and whether it was ([`limit_made`]).
    static MADE: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
}

/// Until this drops, a run whose `$unwind`s, `$lookup`s and `$graphLookup`s
/// make more than so many bytes is refused ([`made`]), for its caller to run
/// the pipeline as one that pulls its documents.
pub struct MadeLimit(Option<(usize, bool)>);

pub fn limit_made(bytes: usize) -> MadeLimit {
    MadeLimit(MADE.with(|m| m.replace(Some((bytes, false)))))
}

impl MadeLimit {
    /// Whether the run was given up.
    pub fn hit(&self) -> bool {
        MADE.with(|m| m.get().is_some_and(|(_, hit)| hit))
    }
}

impl Drop for MadeLimit {
    fn drop(&mut self) {
        MADE.with(|m| m.set(self.0));
    }
}

/// Whether what a run makes is held to a limit ([`limit_made`]).
pub fn made_is_limited() -> bool {
    MADE.with(|m| m.get().is_some())
}

/// Whether a stage may go on to make more than `bytes`, which it has not
/// told [`made`] of.
pub fn made_fits(bytes: usize) -> Result<(), crate::fallback::Fallback> {
    match MADE.with(|m| m.get()) {
        Some((left, _)) if bytes > left => made(bytes),
        _ => Ok(()),
    }
}

/// A stage makes `bytes` more.
pub fn made(bytes: usize) -> Result<(), crate::fallback::Fallback> {
    MADE.with(|m| match m.get() {
        Some((left, _)) if bytes > left => {
            m.set(Some((0, true)));
            // Its caller sees `hit`, and no client this.
            Err(crate::fallback::Fallback::mongo(
                146,
                "a stage made more than is held".to_string(),
            ))
        }
        Some((left, hit)) => {
            m.set(Some((left - bytes, hit)));
            Ok(())
        }
        None => Ok(()),
    })
}

thread_local! {
    /// The `$lookup` that runs makes no array that mongod holds to a limit.
    static JOINS_UNHELD: Cell<bool> = const { Cell::new(false) };
}

/// What [`joins_held`] put in place of what there was.
pub struct JoinsHeld(bool);

/// While it lives, whether what a `$lookup` joins to one document is `held`
/// to a limit: an `$unwind` behind it takes each match as it is found, and a
/// hash join has the whole collection (measured 8.2.11, 2026-12-29).
pub fn joins_held(held: bool) -> JoinsHeld {
    JoinsHeld(JOINS_UNHELD.with(|j| j.replace(!held)))
}

impl Drop for JoinsHeld {
    fn drop(&mut self) {
        JOINS_UNHELD.with(|j| j.set(self.0));
    }
}

/// One more document in a `$lookup`'s result. The classic stage
/// (`DocumentSourceLookUp`) checks the total BEFORE this document is added
/// (4568), so the document that crosses 100 MiB is still taken and only the
/// next one is refused; SBE's join (`addToArrayCapped`) refuses the document
/// that would reach the limit, as a `$push` does (146). Measured 8.2.11,
/// 2026-10-26: 105 one-megabyte documents join, 106 do not.
pub fn lookup_add(
    used: &mut usize,
    count: usize,
    doc: &Document,
    from: &str,
) -> Result<(), crate::fallback::Fallback> {
    if JOINS_UNHELD.with(Cell::get) {
        *used += document_size(doc);
        return Ok(());
    }
    let max = budgets().lookup;
    if crate::sbe::active() {
        let elem = SBE_VALUE + bson_len(doc);
        if *used + elem >= max {
            return Err(crate::fallback::Fallback::mongo(
                146,
                format!(
                    "Used too much memory for a single array. Memory limit: {max} bytes. \
                     The array contains {count} elements and is of size {used} bytes. The \
                     element being added has size {elem} bytes."
                ),
            ));
        }
        *used += elem;
        return Ok(());
    }
    if *used > max {
        return Err(crate::fallback::Fallback::mongo(
            4568,
            format!(
                "Total size of documents in {from} matching pipeline's $lookup stage exceeds \
                 {max} bytes"
            ),
        ));
    }
    *used += document_size(doc);
    Ok(())
}

/// `{_id: <int>, s: <1,000,000 x's>}`, the document every error number
/// above was measured on.
#[cfg(test)]
pub(crate) fn measured_doc(id: i32, len: usize) -> Document {
    bson::doc! { "_id": id, "s": "x".repeat(len) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn bson_len_is_the_encoded_size() {
        let docs = [
            doc! {},
            doc! { "a": 1, "b": "xyz", "c": [1, "two", { "d": 3.5 }], "e": null },
            doc! { "big": "x".repeat(1000), "arr": (0..20).map(Bson::Int64).collect::<Vec<_>>() },
            doc! { "o": bson::oid::ObjectId::new(), "t": true, "dec": Bson::Decimal128(bson::Decimal128::from_bytes([0; 16])) },
        ];
        for d in docs {
            assert_eq!(bson_len(&d), bson::to_vec(&d).unwrap().len(), "{d:?}");
        }
    }

    #[test]
    fn a_built_document_is_sized_as_mongod_sizes_one() {
        // mongod 8.2.1's `totalOutputDataSizeBytes` per `$group` document
        // (2026-11-08): `_id` and `n` int fields named `name(i)`.
        let built = |fields: usize, name: &dyn Fn(usize) -> String| {
            let mut d = doc! { "_id": 1 };
            for i in 0..fields {
                d.insert(name(i), 1);
            }
            built_document_size(&d)
        };
        let short = |i: usize| ((b'a' + i as u8) as char).to_string();
        let ones: Vec<usize> = (0..14).map(|n| built(n, &short)).collect();
        assert_eq!(
            ones,
            [205, 237, 269, 301, 333, 365, 397, 429, 493, 525, 557, 589, 621, 653]
        );
        for (len, size) in [(1, 237), (20, 237), (36, 237), (40, 365), (100, 365)] {
            assert_eq!(built(1, &|_| "a".repeat(len)), size, "a name of {len}");
        }
        let long = |len: usize| move |i: usize| short(i).repeat(len);
        let twenties: Vec<usize> = (0..9).map(|n| built(n, &long(20))).collect();
        assert_eq!(twenties, [205, 237, 269, 365, 365, 621, 621, 621, 621]);
        let thirties: Vec<usize> = (0..9).map(|n| built(n, &long(30))).collect();
        assert_eq!(thirties, [205, 237, 365, 365, 621, 621, 621, 621, 1133]);
        // What a value holds beyond its `Value`: a 1000-byte string 1024.
        assert_eq!(
            built_document_size(&doc! { "_id": 1, "f": "x".repeat(1000) }),
            237 + 1024
        );
    }

    #[test]
    fn a_group_reports_its_accumulators_and_output() {
        // mongod 8.2.1 over 300 documents in 7 groups (2026-11-08): the
        // documents it builds take 1659 bytes; each `$sum` is counted over
        // every group at once, at the build's size of a `$sum` (176 bytes on
        // Linux, 184 on macOS arm64).
        let docs: Vec<Document> = (0..300).map(|i| doc! {"_id": i, "k": i % 7}).collect();
        let spec = Bson::Document(doc! {"_id": "$k", "n": {"$sum": 1}});
        let (out, report) = captured(|| {
            crate::group::group_stage(&spec, &docs, &crate::vars::Vars::new()).unwrap()
        });
        assert_eq!(out.len(), 7);
        // Kept only while explain reads them.
        reset_report();
        crate::group::group_stage(&spec, &docs, &crate::vars::Vars::new()).unwrap();
        assert!(super::report().groups.is_empty());
        assert_eq!(
            report.groups,
            [GroupStats {
                max_accumulator_memory: vec![("n".to_string(), 7 * LAYOUT.sum as i64)],
                total_output_data_size: 1659,
            }]
        );
    }

    #[test]
    fn sizes_match_mongods_error_counts() {
        // mongod 8.2.11 over `{_id: i, s: 1,000,000 x's}`: 1,000,126 per
        // document in `$facet` and `$setWindowFields`.
        assert_eq!(document_size(&measured_doc(1, 1_000_000)), 1_000_126);
        // SBE `$push` of the string: 1,000,014; of the document: 1,000,031.
        assert_eq!(sbe_size(&Bson::String("x".repeat(1_000_000))), 1_000_014);
        assert_eq!(
            sbe_size(&Bson::Document(measured_doc(1, 1_000_000))),
            1_000_031
        );
        // Classic `$addToSet` of 105 strings of 1,000,001-1,000,003 bytes
        // reports 105,004,549 used, its own 144 bytes included (macOS and
        // Linux; 176 on Windows).
        let used: usize = ACCUMULATOR_BASE
            + (0..105)
                .map(|i| classic_size(&Bson::String(format!("{}{i}", "x".repeat(1_000_000)))))
                .sum::<usize>();
        assert_eq!(used, 105_004_549 - 144 + LAYOUT.add_to_set);
    }

    #[test]
    fn a_vector_grows_as_its_library_grows_it() {
        let capacities = |grow: fn(usize) -> usize| -> Vec<usize> {
            std::iter::successors(Some(grow(0)), |&c| Some(grow(c)))
                .take(12)
                .collect()
        };
        assert_eq!(capacities(doubled)[..6], [1, 2, 4, 8, 16, 32]);
        // mongod 8.2.11 for Windows, from a `$median` over 1 to 70 doubles.
        assert_eq!(
            capacities(grown_by_half),
            [1, 2, 3, 4, 6, 9, 13, 19, 28, 42, 63, 94]
        );
    }

    #[test]
    fn code_with_scope_counts_its_holder() {
        // mongod 8.2.11, Linux x86-64 and Windows: a `$first` of 20
        // characters of code and `{a: 1}` holds 96 bytes beyond its own.
        let code = Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
            code: "x".repeat(20),
            scope: doc! { "a": 1 },
        });
        assert_eq!(classic_size(&code), VALUE + LAYOUT.code_w_scope + 20 + 12);
        if !crate::stl::LIBCXX {
            assert_eq!(classic_size(&code), VALUE + 96);
        }
    }

    #[test]
    fn allow_disk_use_is_scoped() {
        assert!(disk_allowed());
        {
            let _off = allow_disk_use(false);
            assert!(!disk_allowed());
        }
        assert!(disk_allowed());
    }
}
