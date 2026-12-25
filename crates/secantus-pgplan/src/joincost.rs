//! PostgreSQL 15's join costing (`initial_cost_hashjoin` /
//! `final_cost_hashjoin`, `initial_cost_mergejoin` / `final_cost_mergejoin`,
//! `eqjoinsel`, `compute_semi_anti_join_factors`,
//! `estimate_hash_bucket_stats`, `ExecChooseHashTableSize`) for a join of two
//! tables on one equality, over tables with no statistics (RP-028).
//!
//! What it decides: whether the plan of a join under an ORDER BY of a join
//! key is a merge join already in that order, or a Sort on top of the
//! cheapest join -- which is whether a cursor over it can scan backward
//! (`ExecSupportsBackwardScan`: a Sort can, a join cannot). Each formula is
//! checked against `EXPLAIN` on PostgreSQL 15.19 in the tests below.

use crate::costsize::clamp_row_est;

const CPU_TUPLE_COST: f64 = 0.01;
const CPU_OPERATOR_COST: f64 = 0.0025;
/// `disable_cost` (`costsize.c`).
const DISABLE_COST: f64 = 1.0e10;

/// One side of the join, as the planner sees it.
#[derive(Debug, Clone, Copy)]
pub struct JoinSide {
    /// Its estimated rows (after its own quals) and the table's tuples.
    pub rows: f64,
    pub tuples: f64,
    /// The cheapest scan: `(startup, total)`.
    pub scan: (f64, f64),
    /// The cheapest scan to start, a sequential scan: `(startup, total)`.
    /// Kept beside `scan` under a LIMIT (`consider_startup`).
    pub startup_scan: (f64, f64),
    /// An index scan in the join key's order, if an index leads with it
    /// (for a join's output, its cheapest path already in that order).
    pub ordered: Option<(f64, f64)>,
    /// The cheapest scan (`scan`) is itself in the key's order: a join's
    /// output whose cheapest path is a merge join on that key, which a
    /// merge join above reads without a Sort.
    pub scan_ordered: bool,
    /// The join key is unique (a one-column primary key or unique index).
    pub unique: bool,
    /// The join key's distinct count (`get_variable_numdistinct`), and
    /// whether it is the 200 default.
    pub ndistinct: f64,
    pub default_ndistinct: bool,
    /// The operators its side of the join clause evaluates: 0 for a column,
    /// 1 for `c + 3`.
    pub key_ops: f64,
    /// The rows of the table the key's column is in, which a hash bucket's
    /// size scales its distinct count by (`estimate_hash_bucket_stats`):
    /// `rows` for a table, the base table's for a join's output.
    pub rel_rows: f64,
    /// The width of its rows (`pathtarget->width`): the columns needed
    /// above it. `None` where it is not known, which prices a hash join on
    /// it as one batch, as before widths were modelled.
    pub width: Option<i64>,
    /// The join's further clauses' keys on this side, in clause order
    /// (`a.x = b.y AND a.z = b.w`: z here when this is `a`); none for a
    /// join on one clause.
    pub extra: ExtraKeys,
    /// The key column's measured null fraction (`stanullfrac`) and its
    /// most common value's frequency, which `estimate_hash_bucket_stats`
    /// scales a hashed side's bucket by (RP-1059): both 0 for a column
    /// never analysed.
    pub null_frac: f64,
    pub mcv_freq: f64,
    /// Its path in the key's order supports mark and restore
    /// (`ExecSupportsMarkRestore`): an index scan does, a join's output
    /// does not, so a merge join reading one as its inner unsorted puts a
    /// Materialize over it.
    pub markable: bool,
}

/// Up to three more join keys of a side, each its distinct count, whether
/// that is the 200 default, and whether the key is unique on its own.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ExtraKeys {
    pub n: usize,
    pub ndistinct: [f64; 3],
    pub default_ndistinct: [bool; 3],
    pub unique: [bool; 3],
}

impl ExtraKeys {
    /// The keys after the first: `(ndistinct, default, unique)` each.
    pub fn of(keys: &[(f64, bool, bool)]) -> Option<ExtraKeys> {
        if keys.len() > 3 {
            return None;
        }
        let mut e = ExtraKeys {
            n: keys.len(),
            ..ExtraKeys::default()
        };
        for (i, &(nd, default, unique)) in keys.iter().enumerate() {
            e.ndistinct[i] = nd;
            e.default_ndistinct[i] = default;
            e.unique[i] = unique;
        }
        Some(e)
    }
}

impl JoinSide {
    /// The planner's numbers for a column of a never-analysed table: the
    /// tuples when unique, else 200 (`DEFAULT_NUM_DISTINCT`), or the tuples
    /// when fewer.
    pub fn ndistinct_for(unique: bool, tuples: f64) -> (f64, bool) {
        if unique || tuples < 200.0 {
            (tuples, false)
        } else {
            (200.0, true)
        }
    }
}

/// `cost_sort` over `rows` rows of an input costing `input_total`, in memory:
/// `(startup, total)`.
fn sort_cost(input_total: f64, rows: f64) -> (f64, f64) {
    let n = rows.max(2.0);
    let startup = input_total + 2.0 * CPU_OPERATOR_COST * n * crate::costsize::pg_log2(n);
    (startup, startup + CPU_OPERATOR_COST * rows)
}

/// `tuplesort_merge_order` for `work_mem`: the tapes a merge pass reads,
/// a tape's buffer and a merge buffer (32 blocks) each, at least 6.
fn tuplesort_merge_order(work_mem_bytes: f64) -> f64 {
    let order = (work_mem_bytes / (2.0 * 8192.0 + 32.0 * 8192.0)).floor();
    order.clamp(6.0, 500.0)
}

/// `cost_sort` (`cost_tuplesort`) over `tuples` rows `width` bytes wide of
/// an input costing `input_total`, of which a LIMIT reads `limit` (`None`
/// for all): an external merge sort when what it keeps outgrows
/// `work_mem` (N log2 N comparisons and its runs' pages, three quarters
/// read in order), a bounded heap when the LIMIT keeps less than half the
/// rows (N log2 2K), else a quicksort (N log2 N); and an operator a row it
/// returns. `(startup, total)`.
pub fn cost_sort(input_total: f64, tuples: f64, width: i64, limit: Option<f64>) -> (f64, f64) {
    cost_sort_disabled(input_total, tuples, width, limit, 0.0)
}

/// [`cost_sort`] with `disable_cost` added to the startup, as `cost_sort`
/// adds it when `enable_sort` is off (RP-1315): `disable` is that cost, or
/// 0.
pub fn cost_sort_disabled(
    input_total: f64,
    tuples: f64,
    width: i64,
    limit: Option<f64>,
    disable: f64,
) -> (f64, f64) {
    cost_sort_with(input_total, tuples, width, limit, disable, WORK_MEM_BYTES)
}

/// [`cost_sort_disabled`] under a `work_mem` of `work_mem_bytes`
/// (`sort_mem`), as the session sets it.
pub fn cost_sort_with(
    input_total: f64,
    tuples: f64,
    width: i64,
    limit: Option<f64>,
    disable: f64,
    work_mem_bytes: f64,
) -> (f64, f64) {
    let input_bytes = relation_byte_size(tuples, width);
    let n = tuples.max(2.0);
    let comparison = 2.0 * CPU_OPERATOR_COST;
    let (output_tuples, output_bytes) = match limit {
        Some(l) if l > 0.0 && l < n => (l, relation_byte_size(l, width)),
        _ => (n, input_bytes),
    };
    let startup = if output_bytes > work_mem_bytes {
        let npages = (input_bytes / 8192.0).ceil();
        let nruns = input_bytes / work_mem_bytes;
        let order = tuplesort_merge_order(work_mem_bytes);
        let log_runs = if nruns > order {
            (nruns.ln() / order.ln()).ceil()
        } else {
            1.0
        };
        let accesses = 2.0 * npages * log_runs;
        comparison * n * crate::costsize::pg_log2(n) + accesses * (0.75 + RANDOM_PAGE_COST * 0.25)
    } else if n > 2.0 * output_tuples || input_bytes > work_mem_bytes {
        comparison * n * crate::costsize::pg_log2(2.0 * output_tuples)
    } else {
        comparison * n * crate::costsize::pg_log2(n)
    };
    // `cost_sort` adds `disable_cost` before the input's cost.
    let startup = (startup + disable) + input_total;
    (startup, startup + CPU_OPERATOR_COST * n)
}

/// `random_page_cost`.
const RANDOM_PAGE_COST: f64 = 4.0;

/// `initial_cost_mergejoin` / `final_cost_mergejoin` over whole pathlists
/// (`JoinRel::add_paths_general`): each side read presorted
/// (`*_by_index`) or through a `cost_sort` of its path (an external sort
/// when it outgrows `work_mem`, `width` known); the inner side's
/// rescanned tuples, none when it is unique and its clause the join's
/// only qual (`skip_mark_restore`); the inner materialised when that is
/// cheaper, when it is presorted by a path that cannot mark and restore
/// (`ExecSupportsMarkRestore`: only an index scan here; `inner_markable`),
/// or when its Sort outgrows `work_mem`. Join filters costing `qp` a tuple
/// on each tuple the merge clause passes.
fn merge_join_full(
    outer: &JoinSide,
    inner: &JoinSide,
    by_index: (bool, bool),
    scansel: (f64, f64, f64, f64),
    qp: f64,
    inner_markable: bool,
) -> Option<(f64, f64)> {
    merge_join_plan(outer, inner, by_index, scansel, qp, inner_markable)
        .map(|m| (m.startup, m.total))
}

/// [`merge_join_full`]'s plan: the join's cost and each input's, a
/// presorted input's being its path's and a sorted one's its Sort's.
/// `scansel` is `mergejoinscansel`'s fractions (outer start, outer end,
/// inner start, inner end): `initial_cost_mergejoin` charges each input's
/// startup up to its start fraction and its run between the two, and the
/// clause on the rows read (RP-401).
fn merge_join_plan(
    outer: &JoinSide,
    inner: &JoinSide,
    (outer_by_index, inner_by_index): (bool, bool),
    (os, oe, is, ie): (f64, f64, f64, f64),
    qp: f64,
    inner_markable: bool,
) -> Option<MergePlan> {
    let input = |side: &JoinSide, by_index: bool| -> Option<(f64, f64)> {
        if by_index {
            side.ordered
        } else {
            Some(cost_sort(side.scan.1, side.rows, side.width?, None))
        }
    };
    let osort = input(outer, outer_by_index)?;
    let isort = input(inner, inner_by_index)?;
    let (outer_path_rows, inner_path_rows) = (outer.rows.max(1.0), inner.rows.max(1.0));
    let outer_skip_rows = (outer_path_rows * os).round_ties_even();
    let inner_skip_rows = (inner_path_rows * is).round_ties_even();
    let outer_rows = clamp_row_est(outer_path_rows * oe);
    let inner_rows = clamp_row_est(inner_path_rows * ie);
    // Readjusted for the rounding above.
    let os = outer_skip_rows / outer_path_rows;
    let is = inner_skip_rows / inner_path_rows;
    let oe = outer_rows / outer_path_rows;
    let ie = inner_rows / inner_path_rows;
    let mut startup = osort.0 + (osort.1 - osort.0) * os;
    let mut run = (osort.1 - osort.0) * (oe - os);
    startup += isort.0 + (isort.1 - isort.0) * is;
    let inner_run = (isort.1 - isort.0) * (ie - is);
    let tuples = clamp_row_est(outer.rows * inner.rows * join_selectivity(outer, inner));
    let skip_mark_restore = inner.unique && qp == 0.0;
    let rescanned = if skip_mark_restore {
        0.0
    } else {
        (tuples - inner_path_rows).max(0.0)
    };
    let ratio = 1.0 + rescanned / inner_rows;
    let bare = inner_run * ratio;
    let materialized = inner_run + CPU_OPERATOR_COST * inner_rows * ratio;
    let materialize = !skip_mark_restore
        && (materialized < bare
            || (inner_by_index && !inner_markable)
            || (!inner_by_index && relation_byte_size(inner.rows, inner.width?) > WORK_MEM_BYTES));
    run += if materialize { materialized } else { bare };
    let qual = clause_cost(outer, inner);
    startup += qual * (outer_skip_rows + inner_skip_rows * ratio);
    run += qual * ((outer_rows - outer_skip_rows) + (inner_rows - inner_skip_rows) * ratio);
    run += (CPU_TUPLE_COST + qp) * tuples;
    let material =
        materialize.then_some((isort.0, isort.1 + 2.0 * CPU_OPERATOR_COST * inner_path_rows));
    Some(MergePlan {
        startup,
        total: startup + run,
        outer_sort: osort,
        inner_sort: isort,
        material,
        presorted: (outer_by_index, inner_by_index),
    })
}

/// A merge reading both inputs whole (`mergejoinscansel` not applied).
const WHOLE: (f64, f64, f64, f64) = (0.0, 1.0, 0.0, 1.0);

/// The join clause's cost a tuple (`cost_qual_eval`): its `=` and each
/// side's own operators.
fn clause_cost(outer: &JoinSide, inner: &JoinSide) -> f64 {
    CPU_OPERATOR_COST * (1.0 + outer.extra.n as f64 + outer.key_ops + inner.key_ops)
}

/// `eqjoinsel` with no MCV lists: `(1 - nullfrac1)(1 - nullfrac2) /
/// max(nd1, nd2)`, a clause each, the clauses' selectivities multiplied
/// (`clauselist_selectivity`). A plain or LEFT join's semi-join factors
/// use this too (the special join info's type is not SEMI).
fn join_selectivity(outer: &JoinSide, inner: &JoinSide) -> f64 {
    let mut sel = (1.0 - outer.null_frac) * (1.0 - inner.null_frac)
        / outer.ndistinct.max(inner.ndistinct).max(1.0);
    for i in 0..outer.extra.n.min(inner.extra.n) {
        sel *= 1.0
            / outer.extra.ndistinct[i]
                .max(inner.extra.ndistinct[i])
                .max(1.0);
    }
    sel
}

/// The join's estimated rows (`calc_joinrel_size_estimate`); a LEFT join
/// keeps at least every outer row.
pub fn join_rows(outer: &JoinSide, inner: &JoinSide, left: bool) -> f64 {
    join_rows_sel(outer, inner, left, join_selectivity(outer, inner))
}

/// [`join_rows`] with the clause's selectivity `sel` (`eqjoinsel` over the
/// keys' statistics, RP-1059).
pub fn join_rows_sel(outer: &JoinSide, inner: &JoinSide, left: bool, sel: f64) -> f64 {
    let n = outer.rows * inner.rows * sel;
    clamp_row_est(if left { n.max(outer.rows) } else { n })
}

/// A FULL join's estimated rows (`calc_joinrel_size_estimate`): at least
/// every row of either side.
pub fn full_join_rows(a: &JoinSide, b: &JoinSide) -> f64 {
    full_join_rows_sel(a, b, join_selectivity(a, b))
}

/// [`full_join_rows`] with the clause's selectivity `sel` (RP-1059).
pub fn full_join_rows_sel(a: &JoinSide, b: &JoinSide, sel: f64) -> f64 {
    let n = a.rows * b.rows * sel;
    clamp_row_est(n.max(a.rows).max(b.rows))
}

/// `ExecChooseHashTableSize`'s buckets for a hashed side estimated at
/// `rows`: a power of two at least the rows, at least 1,024.
pub fn hash_buckets(rows: f64) -> usize {
    (rows.max(1.0).ceil() as usize)
        .max(1024)
        .next_power_of_two()
}

/// The bucket of a hash join's table a key `v` of type `ty` lands in
/// (`ExecHashGetHashValue`, `ExecHashGetBucketAndBatch`): the type's hash
/// function's value, masked; a NULL a right join keeps hashes as 0. `None`
/// for a type whose hash is not modelled.
pub fn hash_bucket(v: &bson::Bson, ty: &str, nbuckets: usize) -> Option<usize> {
    let hash = match v {
        bson::Bson::Null => 0,
        v => crate::hashfn::plain_hash(v, ty)?,
    };
    Some(hash as usize & (nbuckets - 1))
}

/// `work_mem` x `hash_mem_multiplier` (`get_hash_memory_limit`), at
/// PostgreSQL 15's defaults of 4 MB and 2.0.
const HASH_MEM_BYTES: u64 = 4096 * 1024 * 2;

fn maxalign(n: u64) -> u64 {
    (n + 7) & !7
}

/// `ExecChooseHashTableSize` for a hashed side of `rows` rows `width` bytes
/// wide, its skew allowance counted (the planner always counts it, and the
/// executor does for an outer key that is a table's column, which a chain's
/// always is): `(nbuckets, nbatch)`.
pub fn hash_table_size(rows: f64, width: i64) -> (u64, u64) {
    hash_table_size_with(rows, width, None)
}

/// [`hash_table_size`] of a Parallel Hash (`try_combined_hash_mem`, RP-1706):
/// with `Some(workers)` the participants' `hash_mem` combined -- the
/// workers' and the leader's -- where that holds the table in one batch,
/// else each participant's own, as with `None`.
pub fn hash_table_size_with(rows: f64, width: i64, combined: Option<u32>) -> (u64, u64) {
    // HJTUPLE_OVERHEAD (16), MAXALIGN(SizeofMinimalTupleHeader) (16).
    let ntuples = if rows <= 0.0 { 1000.0 } else { rows };
    let tupsize = 16 + 16 + maxalign(width.max(0) as u64);
    let inner_rel_bytes = ntuples * tupsize as f64;
    let mut hash_table_bytes = match combined {
        Some(workers) => HASH_MEM_BYTES * (u64::from(workers) + 1),
        None => HASH_MEM_BYTES,
    };
    // The skew table: 2% of the memory, at a tuple, eight bucket pointers,
    // an int and a HashSkewBucket (16) per most common value.
    let bytes_per_mcv = tupsize + 8 * 8 + 4 + 16;
    let skew_mcvs = (hash_table_bytes / bytes_per_mcv) * 2 / 100;
    hash_table_bytes -= skew_mcvs * bytes_per_mcv;
    // A HashJoinTuple pointer a bucket; MaxAllocSize / 8 at most.
    let max_pointers = prev_power_of_two((hash_table_bytes / 8).min(0x3fff_ffff / 8));
    let max_pointers = max_pointers.min(i32::MAX as u64 / 2 + 1);
    let dbuckets = ntuples.ceil().min(max_pointers as f64);
    let mut nbuckets = (dbuckets as u64).max(1024).next_power_of_two();
    let mut nbatch = 1;
    if inner_rel_bytes + (8 * nbuckets) as f64 > hash_table_bytes as f64 {
        // Combined, it would still take batches: each participant's own
        // `hash_mem` then.
        if combined.is_some() {
            return hash_table_size_with(rows, width, None);
        }
        let bucket_size = tupsize + 8;
        let sbuckets = if hash_table_bytes <= bucket_size {
            1
        } else {
            (hash_table_bytes / bucket_size).next_power_of_two()
        };
        nbuckets = sbuckets.min(max_pointers).next_power_of_two();
        let bucket_bytes = nbuckets * 8;
        let dbatch = (inner_rel_bytes / (hash_table_bytes - bucket_bytes) as f64)
            .ceil()
            .min(max_pointers as f64);
        nbatch = (dbatch as u64).max(2).next_power_of_two();
    }
    (nbuckets, nbatch)
}

fn prev_power_of_two(n: u64) -> u64 {
    if n == 0 {
        0
    } else {
        1 << (63 - n.leading_zeros())
    }
}

/// A join key's hash (`ExecHashGetHashValue` over one key): the type's hash
/// function's value; `None` for a type whose hash is not modelled.
pub fn hash_value(v: &bson::Bson, ty: &str) -> Option<u32> {
    crate::hashfn::plain_hash(v, ty)
}

/// The batch a row whose key hashes to `hash` joins in
/// (`ExecHashGetBucketAndBatch`): its hash rotated right by log2(nbuckets),
/// masked by nbatch - 1.
pub fn hash_batch(hash: u32, nbuckets: u64, nbatch: u64) -> u64 {
    if nbatch <= 1 {
        return 0;
    }
    u64::from(hash.rotate_right(nbuckets.trailing_zeros())) & (nbatch - 1)
}

/// `page_size`: the 8 kB pages `rows` rows of `width` bytes take, at a
/// heap tuple header (23, aligned to 24) each.
fn page_size(rows: f64, width: i64) -> f64 {
    (rows * (maxalign(width.max(0) as u64) + 24) as f64 / 8192.0).ceil()
}

/// A hash join with `inner` hashed: `(startup, total)`.
pub fn hash_join(outer: &JoinSide, inner: &JoinSide) -> (f64, f64) {
    hash_join_qp(outer, inner, 0.0)
}

/// `hash_join` evaluating join filters costing `qp` a tuple on each tuple
/// the hash clause passes (`final_cost_hashjoin`'s `qp_qual_cost` over
/// `hashjointuples`).
fn hash_join_qp(outer: &JoinSide, inner: &JoinSide, qp: f64) -> (f64, f64) {
    hash_join_core(
        outer,
        inner,
        qp,
        join_selectivity(outer, inner),
        1.0,
        &[],
        None,
    )
}

/// One join key's statistics as `eqjoinsel` and
/// `estimate_hash_bucket_stats` read them from its `pg_statistic` row
/// (`selfuncs.c`): its distinct count (`get_variable_numdistinct`) and
/// whether that is the 200 default, its null fraction, and its most common
/// values with their frequencies (keys compared bytewise, the type's
/// equality).
#[derive(Debug, Clone, Copy)]
pub struct KeyStats<'a> {
    pub ndistinct: f64,
    pub default_ndistinct: bool,
    pub null_frac: f64,
    pub mcv: &'a [(Vec<u8>, f32)],
}

/// `eqjoinsel_inner` (PostgreSQL 15 `selfuncs.c`): with both sides' MCV
/// lists, the matched MCVs' frequency products plus the unmatched and
/// non-MCV remainders spread over the distinct values left, the smaller of
/// the two directions; without them, `(1 - nullfrac1)(1 - nullfrac2)` over
/// the larger distinct count.
pub fn eqjoinsel_inner(k1: &KeyStats<'_>, k2: &KeyStats<'_>) -> f64 {
    let clamp = |p: f64| p.clamp(0.0, 1.0);
    let (nd1, nd2) = (k1.ndistinct, k2.ndistinct);
    if !k1.mcv.is_empty() && !k2.mcv.is_empty() {
        let mut has1 = vec![false; k1.mcv.len()];
        let mut has2 = vec![false; k2.mcv.len()];
        let mut matchprodfreq = 0.0f64;
        let mut nmatches = 0usize;
        for (i, (v1, f1)) in k1.mcv.iter().enumerate() {
            for (j, (v2, f2)) in k2.mcv.iter().enumerate() {
                if has2[j] || v1 != v2 {
                    continue;
                }
                has1[i] = true;
                has2[j] = true;
                // float4 * float4 is a float4 in C, added to a double.
                matchprodfreq += f64::from(f1 * f2);
                nmatches += 1;
                break;
            }
        }
        let matchprodfreq = clamp(matchprodfreq);
        let (mut matchfreq1, mut unmatchfreq1) = (0.0f64, 0.0f64);
        for (i, (_, f)) in k1.mcv.iter().enumerate() {
            if has1[i] {
                matchfreq1 += f64::from(*f);
            } else {
                unmatchfreq1 += f64::from(*f);
            }
        }
        let matchfreq1 = clamp(matchfreq1);
        let unmatchfreq1 = clamp(unmatchfreq1);
        let (mut matchfreq2, mut unmatchfreq2) = (0.0f64, 0.0f64);
        for (j, (_, f)) in k2.mcv.iter().enumerate() {
            if has2[j] {
                matchfreq2 += f64::from(*f);
            } else {
                unmatchfreq2 += f64::from(*f);
            }
        }
        let matchfreq2 = clamp(matchfreq2);
        let unmatchfreq2 = clamp(unmatchfreq2);
        let otherfreq1 = clamp(1.0 - k1.null_frac - matchfreq1 - unmatchfreq1);
        let otherfreq2 = clamp(1.0 - k2.null_frac - matchfreq2 - unmatchfreq2);
        let (n1, n2, m) = (k1.mcv.len() as f64, k2.mcv.len() as f64, nmatches as f64);
        let mut totalsel1 = matchprodfreq;
        if nd2 > n2 {
            totalsel1 += unmatchfreq1 * otherfreq2 / (nd2 - n2);
        }
        if nd2 > m {
            totalsel1 += otherfreq1 * (otherfreq2 + unmatchfreq2) / (nd2 - m);
        }
        let mut totalsel2 = matchprodfreq;
        if nd1 > n1 {
            totalsel2 += unmatchfreq2 * otherfreq1 / (nd1 - n1);
        }
        if nd1 > m {
            totalsel2 += otherfreq2 * (otherfreq1 + unmatchfreq1) / (nd1 - m);
        }
        clamp(totalsel1.min(totalsel2))
    } else {
        let sel = (1.0 - k1.null_frac) * (1.0 - k2.null_frac);
        clamp(if nd1 > nd2 { sel / nd1 } else { sel / nd2 })
    }
}

/// A hash join with `inner` hashed whose clauses' selectivity is `sel`
/// and whose inner keys' statistics are `inner_keys`, one per hash clause
/// in clause order (`estimate_hash_bucket_stats` with each column's null
/// fraction and its first MCV's frequency, RP-330; several clauses,
/// RP-374): `(startup, total)`. The sides' `extra.n` must be one less than
/// the clauses.
pub fn hash_join_stats(
    outer: &JoinSide,
    inner: &JoinSide,
    sel: f64,
    inner_keys: &[KeyStats<'_>],
) -> (f64, f64) {
    hash_join_core(outer, inner, 0.0, sel, 1.0, inner_keys, None)
}

/// [`hash_join_stats`] with join filters beside the hash clauses: `qp`
/// their cost a tuple, `filter_sel` their selectivity. `final_cost_hashjoin`
/// charges them on each tuple the hash clauses pass, which for a unique
/// inner side are the outer rows that find their match
/// (`compute_semi_anti_join_factors` over every join clause, the filters
/// included, RP-381).
pub fn hash_join_stats_filtered(
    outer: &JoinSide,
    inner: &JoinSide,
    sel: f64,
    filter_sel: f64,
    qp: f64,
    inner_keys: &[KeyStats<'_>],
) -> (f64, f64) {
    hash_join_core(outer, inner, qp, sel, filter_sel, inner_keys, None)
}

/// An anti join hashing `inner` (RP-908): `final_cost_hashjoin`'s
/// JOIN_ANTI, each outer row's probe stopping at its first match, the
/// join's tuples the outer rows that match none. `factors` are
/// `compute_semi_anti_join_factors`' `(outer match fraction, match
/// count)`; `sel` is the inner-join selectivity. Both are over every
/// joinqual, its join filters included, whose operators cost `qp` a
/// tuple, charged with `cpu_tuple_cost` on each of the join's tuples
/// (RP-1237).
pub fn hash_anti_join(
    outer: &JoinSide,
    inner: &JoinSide,
    sel: f64,
    factors: (f64, f64),
    qp: f64,
    inner_keys: &[KeyStats<'_>],
) -> (f64, f64) {
    hash_join_core(
        outer,
        inner,
        qp,
        sel,
        1.0,
        inner_keys,
        Some((factors, true, false)),
    )
}

/// A semi join hashing `inner` (RP-411): `final_cost_hashjoin`'s
/// JOIN_SEMI, each outer row's probe stopping at its first match as an
/// anti join's does, the join's tuples the outer rows that match.
/// `factors` and `sel` as [`hash_anti_join`]'s.
pub fn hash_semi_join(
    outer: &JoinSide,
    inner: &JoinSide,
    sel: f64,
    factors: (f64, f64),
    inner_keys: &[KeyStats<'_>],
) -> (f64, f64) {
    hash_join_core(
        outer,
        inner,
        0.0,
        sel,
        1.0,
        inner_keys,
        Some((factors, false, false)),
    )
}

/// An outer join hashing an `inner_unique` `inner` (RP-1495):
/// `final_cost_hashjoin` with `compute_semi_anti_join_factors`' `factors`
/// given, where [`hash_join_stats_filtered`] takes them from the inner
/// selectivity. `qp` is the join filters' cost a matched tuple.
pub fn hash_join_inner_unique(
    outer: &JoinSide,
    inner: &JoinSide,
    sel: f64,
    factors: (f64, f64),
    qp: f64,
    inner_keys: &[KeyStats<'_>],
) -> (f64, f64) {
    hash_join_core(
        outer,
        inner,
        qp,
        sel,
        1.0,
        inner_keys,
        Some((factors, false, false)),
    )
}

/// The inner join of `outer` to a `UniquePath` of the inner relation
/// hashed (`create_unique_path`, RP-411): priced with the inner relation's
/// semi-join `factors`, as `final_cost_hashjoin` prices an `inner_unique`
/// join, and each bucket holding at most one entry (`innerbucketsize =
/// 1.0 / virtualbuckets`, no MCV frequency).
pub fn hash_join_over_unique_path(
    outer: &JoinSide,
    inner: &JoinSide,
    sel: f64,
    factors: (f64, f64),
    inner_keys: &[KeyStats<'_>],
) -> (f64, f64) {
    hash_join_core(
        outer,
        inner,
        0.0,
        sel,
        1.0,
        inner_keys,
        Some((factors, false, true)),
    )
}

/// `nd2` clamped to the inner relation's `inner_rows`, as `eqjoinsel_semi`
/// clamps it, and whether it is still the default: a clamped count is
/// "not a default estimate" there (RP-411).
fn clamped_nd2(k2: &KeyStats<'_>, inner_rows: f64) -> (f64, bool) {
    if k2.ndistinct >= inner_rows {
        (inner_rows, false)
    } else {
        (k2.ndistinct, k2.default_ndistinct)
    }
}

/// `eqjoinsel_semi` (also JOIN_ANTI's) of `k1 = k2` where neither key has
/// a most-common-values list: the share of the outer rows with a match,
/// `nd2` clamped to the inner relation's `inner_rows`. `None` where an
/// MCV list would be compared, which this does not model.
pub fn eqjoinsel_semi_no_mcv(k1: &KeyStats<'_>, k2: &KeyStats<'_>, inner_rows: f64) -> Option<f64> {
    if !k1.mcv.is_empty() || !k2.mcv.is_empty() {
        return None;
    }
    let nd1 = k1.ndistinct;
    let (nd2, default2) = clamped_nd2(k2, inner_rows);
    Some(if k1.default_ndistinct || default2 {
        0.5 * (1.0 - k1.null_frac)
    } else if nd1 <= nd2 || nd2 < 0.0 {
        1.0 - k1.null_frac
    } else {
        nd2 / nd1 * (1.0 - k1.null_frac)
    })
}

/// `eqjoinsel`'s bound on a semi or anti join's selectivity `semi`
/// (PostgreSQL 15 `selfuncs.c`, JOIN_SEMI / JOIN_ANTI): never more rows
/// than the inner join of the same inputs, `N1 * Ssemi <= N1 * N2 *
/// Sinner`, so `Ssemi <= N2 * Sinner` -- `inner_rows` the inner
/// relation's estimate, `inner` the clause's `eqjoinsel_inner`. It bites
/// where `eqjoinsel_semi` punts to its half (an expression key against a
/// filtered inner side: `a + 0 in (select a from e e2 where e2.b = 'v3')`
/// is `rows=100`, RP-411).
pub fn clamp_semi_selec(semi: f64, inner: f64, inner_rows: f64) -> f64 {
    semi.min(inner_rows * inner)
}

/// `eqjoinsel_semi` (PostgreSQL 15 `selfuncs.c`) of `k1 = k2`, the share
/// of the outer rows with a match, `nd2` clamped to the inner relation's
/// `inner_rows`. With both sides' MCV lists the matched outer MCVs are
/// certain, and of the rest a fraction `nd2 / nd1` of the distinct values
/// left (half where either count is the default) is taken to match, the
/// inner list cut to `nd2` entries; otherwise [`eqjoinsel_semi_no_mcv`]'s
/// formula, which PostgreSQL also uses where only one side has a list.
pub fn eqjoinsel_semi(k1: &KeyStats<'_>, k2: &KeyStats<'_>, inner_rows: f64) -> f64 {
    if k1.mcv.is_empty() || k2.mcv.is_empty() {
        let bare = |k: &KeyStats<'_>| KeyStats { mcv: &[], ..*k };
        return eqjoinsel_semi_no_mcv(&bare(k1), &bare(k2), inner_rows).expect("no MCV lists");
    }
    let mut nd1 = k1.ndistinct;
    let (mut nd2, default2) = clamped_nd2(k2, inner_rows);
    let clamped2 = (k2.mcv.len() as f64).min(nd2).max(0.0) as usize;
    let mut has2 = vec![false; clamped2];
    let mut matchfreq1 = 0.0f64;
    let mut nmatches = 0.0f64;
    for (v1, f1) in k1.mcv {
        for (j, (v2, _)) in k2.mcv.iter().take(clamped2).enumerate() {
            if has2[j] || v1 != v2 {
                continue;
            }
            has2[j] = true;
            matchfreq1 += f64::from(*f1);
            nmatches += 1.0;
            break;
        }
    }
    let matchfreq1 = matchfreq1.clamp(0.0, 1.0);
    let uncertainfrac = if !k1.default_ndistinct && !default2 {
        nd1 -= nmatches;
        nd2 -= nmatches;
        if nd1 <= nd2 || nd2 < 0.0 {
            1.0
        } else {
            nd2 / nd1
        }
    } else {
        0.5
    };
    let uncertain = (1.0 - matchfreq1 - k1.null_frac).clamp(0.0, 1.0);
    matchfreq1 + uncertainfrac * uncertain
}

fn hash_join_core(
    outer: &JoinSide,
    inner: &JoinSide,
    qp: f64,
    sel: f64,
    filter_sel: f64,
    inner_keys: &[KeyStats<'_>],
    semi_anti: Option<((f64, f64), bool, bool)>,
) -> (f64, f64) {
    hash_join_core_sized(
        outer, inner, qp, sel, filter_sel, inner_keys, semi_anti, None,
    )
}

/// A partial hash join (`try_partial_hashjoin_path`, RP-1706): `outer` a
/// partial path, each side's `rows` what one participant returns, and
/// `inner` a partial path too where `parallel_hash` holds `(its rows over
/// every participant, the outer path's workers)` -- one hash table the
/// participants build together, sized over all its rows in their combined
/// `hash_mem` (`initial_cost_hashjoin`) -- or the inner side's whole path,
/// which each participant hashes for itself, with `None`. `sel` and
/// `inner_keys` are the clause's, as [`hash_join_stats`] takes them:
/// `(startup, total)`.
pub fn hash_join_partial(
    outer: &JoinSide,
    inner: &JoinSide,
    sel: f64,
    inner_keys: &[KeyStats<'_>],
    parallel_hash: Option<(f64, u32)>,
) -> (f64, f64) {
    hash_join_core_sized(outer, inner, 0.0, sel, 1.0, inner_keys, None, parallel_hash)
}

/// [`hash_join_core`], the hash table sized over `combined`'s rows in the
/// participants' combined `hash_mem` where it holds `Some((rows,
/// workers))` (a Parallel Hash).
#[allow(clippy::too_many_arguments)]
fn hash_join_core_sized(
    outer: &JoinSide,
    inner: &JoinSide,
    qp: f64,
    sel: f64,
    filter_sel: f64,
    inner_keys: &[KeyStats<'_>],
    semi_anti: Option<((f64, f64), bool, bool)>,
    combined: Option<(f64, u32)>,
) -> (f64, f64) {
    // The semi or anti join's factors, whether it is an anti join, and
    // whether the inner side is a `UniquePath`.
    let unique_path = semi_anti.is_some_and(|(_, _, u)| u);
    let mut startup = outer.scan.0 + inner.scan.1;
    let mut run = outer.scan.1 - outer.scan.0;
    // `initial_cost_hashjoin`: each hash clause is evaluated once per
    // inner row to build and once per outer row to probe (RP-374).
    let clauses = 1.0 + outer.extra.n as f64;
    startup += (CPU_OPERATOR_COST * clauses + CPU_TUPLE_COST) * inner.rows;
    // PostgreSQL on arm64 contracts `run_cost += a * b` into a fused
    // multiply-add (`initial_cost_hashjoin`, `final_cost_hashjoin`), which
    // decides the last printed digit (RP-364).
    run = (CPU_OPERATOR_COST * clauses).mul_add(outer.rows, run);
    // ExecChooseHashTableSize; a side whose width is not known is priced
    // as one batch of a power of two at least the rows, at least 1,024.
    let (nbuckets, nbatch) = match inner.width {
        Some(w) => match combined {
            Some((rows, workers)) => hash_table_size_with(rows, w, Some(workers)),
            None => hash_table_size(inner.rows, w),
        },
        None => (
            (inner.rows.max(1.0).ceil() as u64)
                .next_power_of_two()
                .max(1024),
            1,
        ),
    };
    // Batches write the inner side out once and the outer side out and
    // back (`initial_cost_hashjoin`).
    if nbatch > 1 {
        let innerpages = page_size(inner.rows, inner.width.unwrap_or(0));
        let outerpages = page_size(outer.rows, outer.width.unwrap_or(0));
        startup += innerpages;
        run += innerpages + 2.0 * outerpages;
    }
    // `final_cost_hashjoin`'s virtual buckets: every batch's.
    let buckets = nbuckets as f64 * nbatch as f64;
    // estimate_hash_bucket_stats: 0.1 for a default distinct count; of
    // several hash clauses the smallest bucket (`final_cost_hashjoin`).
    let bucket_of = |nd: f64, default: bool| {
        if default {
            return 0.1;
        }
        let mut nd = nd;
        if inner.tuples > 0.0 {
            nd = clamp_row_est(nd * inner.rel_rows / inner.tuples);
        }
        let f = if nd > buckets {
            1.0 / buckets
        } else {
            1.0 / nd
        };
        f.clamp(1.0e-6, 1.0)
    };
    let bucketsize = if unique_path {
        // A unique-ified inner side has one entry a key.
        1.0 / buckets
    } else if inner_keys.is_empty() {
        let mut b = bucket_of(inner.ndistinct, inner.default_ndistinct);
        // A measured key's most common value scales its bucket up by how
        // much more common it is than the average value, over the raw
        // relation's distinct count, and one that alone overflows
        // `hash_mem` disables the path (`estimate_hash_bucket_stats`,
        // `final_cost_hashjoin`), as the statistics branch below does
        // (RP-1059). A column never analysed has no MCVs.
        if inner.mcv_freq > 0.0 && !inner.default_ndistinct {
            let avgfreq = (1.0 - inner.null_frac) / inner.ndistinct;
            if avgfreq > 0.0 && inner.mcv_freq > avgfreq {
                b = (b * inner.mcv_freq / avgfreq).clamp(1.0e-6, 1.0);
            }
            let mcv_rows = clamp_row_est(inner.rows * inner.mcv_freq);
            let bytes = mcv_rows * (maxalign(inner.width.unwrap_or(0).max(0) as u64) + 24) as f64;
            if bytes > HASH_MEM_BYTES as f64 {
                startup += DISABLE_COST;
            }
        }
        for i in 0..inner.extra.n {
            b = b.min(bucket_of(
                inner.extra.ndistinct[i],
                inner.extra.default_ndistinct[i],
            ));
        }
        b
    } else {
        // `estimate_hash_bucket_stats` with statistics, per hash clause: a
        // bucket's fraction scaled up by how much more common the first
        // MCV is than the average value. `final_cost_hashjoin` keeps the
        // smallest bucket fraction and the smallest MCV frequency of the
        // clauses, and disables a hash join whose most common value alone
        // overflows `hash_mem` (RP-374).
        let mut bucket = 1.0_f64;
        let mut mcv_min = 1.0_f64;
        for k in inner_keys {
            let mut f = bucket_of(k.ndistinct, k.default_ndistinct);
            let mcv_freq = k.mcv.first().map_or(0.0, |m| f64::from(m.1));
            if !k.default_ndistinct {
                // The average frequency is the RAW relation's: taken
                // before the distinct count is scaled to the rows the
                // scan's restriction leaves (RP-364).
                let avgfreq = (1.0 - k.null_frac) / k.ndistinct;
                if avgfreq > 0.0 && mcv_freq > avgfreq {
                    f = (f * mcv_freq / avgfreq).clamp(1.0e-6, 1.0);
                }
            }
            bucket = bucket.min(f);
            mcv_min = mcv_min.min(mcv_freq);
        }
        let mcv_rows = clamp_row_est(inner.rows * mcv_min);
        let bytes = mcv_rows * (maxalign(inner.width.unwrap_or(0).max(0) as u64) + 24) as f64;
        if bytes > HASH_MEM_BYTES as f64 {
            startup += DISABLE_COST;
        }
        bucket
    };
    let tuples = if inner.unique || semi_anti.is_some() {
        let (match_frac, match_count) = semi_anti.map(|(f, _, _)| f).unwrap_or_else(|| {
            let match_frac = sel * filter_sel;
            (match_frac, (match_frac * inner.rows / match_frac).max(1.0))
        });
        let matched = (outer.rows * match_frac).round_ties_even();
        let scan_frac = 2.0 / (match_count + 1.0);
        run += clause_cost(outer, inner)
            * matched
            * clamp_row_est(inner.rows * bucketsize * scan_frac)
            * 0.5;
        run += clause_cost(outer, inner)
            * (outer.rows - matched)
            * clamp_row_est(inner.rows / buckets)
            * 0.05;
        if semi_anti.is_some_and(|(_, anti, _)| anti) {
            outer.rows - matched
        } else {
            matched
        }
    } else {
        run +=
            clause_cost(outer, inner) * outer.rows * clamp_row_est(inner.rows * bucketsize) * 0.5;
        // `approx_tuple_count` multiplies the selectivity first, which can
        // round apart from the rows multiplied first (8064.500000000001
        // over two never-analysed tables, RP-1297).
        clamp_row_est(sel * outer.rows * inner.rows)
    };
    run = (CPU_TUPLE_COST + qp).mul_add(tuples, run);
    (startup, startup + run)
}

/// `get_variable_range`: a column's least and greatest value its
/// statistics record -- the histogram's ends and every most common value --
/// as keys. `None` with no statistics, or for keys this module cannot order
/// (`Column::ineq_sel` declines them too).
fn variable_range(col: &crate::colstats::Column<'_>) -> Option<(Vec<u8>, Vec<u8>)> {
    let (_, slots) = col.stats?;
    if !col.numeric && col.scalar.is_none() && !(col.ordered && slots.histogram.len() < 2) {
        return None;
    }
    let mut keys = slots
        .histogram
        .first()
        .into_iter()
        .chain(slots.histogram.last())
        .chain(slots.mcv.iter().map(|(k, _)| k));
    let first = keys.next()?.clone();
    let (mut min, mut max) = (first.clone(), first);
    for k in keys {
        if *k < min {
            min = k.clone();
        }
        if *k > max {
            max = k.clone();
        }
    }
    Some((min, max))
}

/// `mergejoinscansel` for an ascending merge on `left = right` (NULLs
/// last): the fractions of each input scanned before the first join pair
/// and up to the last, `(left start, left end, right start, right end)`.
/// Each end is `scalarineqsel(var <= other's max)`, each start
/// `scalarineqsel(var < other's min)`; only the smaller end below 1 and
/// the larger start above 0 are believed, a default estimate never is.
/// `None` where a selectivity is one this module does not compute.
pub fn mergejoinscansel(
    left: &crate::colstats::Column<'_>,
    right: &crate::colstats::Column<'_>,
) -> Option<(f64, f64, f64, f64)> {
    use crate::colstats::DEFAULT_INEQ_SEL;
    let (mut ls, mut le, mut rs, mut re) = (0.0, 1.0, 0.0, 1.0);
    let (Some((lmin, lmax)), Some((rmin, rmax))) = (variable_range(left), variable_range(right))
    else {
        return Some((ls, le, rs, re));
    };
    let believed = |s: f64| (s != DEFAULT_INEQ_SEL).then_some(s);
    if let Some(s) = believed(left.ineq_sel(&rmax, false, true)?) {
        le = s;
    }
    if let Some(s) = believed(right.ineq_sel(&lmax, false, true)?) {
        re = s;
    }
    if le > re {
        le = 1.0;
    } else if le < re {
        re = 1.0;
    } else {
        le = 1.0;
        re = 1.0;
    }
    if let Some(s) = believed(left.ineq_sel(&rmin, false, false)?) {
        ls = s;
    }
    if let Some(s) = believed(right.ineq_sel(&lmin, false, false)?) {
        rs = s;
    }
    if ls < rs {
        ls = 0.0;
    } else if ls > rs {
        rs = 0.0;
    } else {
        ls = 0.0;
        rs = 0.0;
    }
    if ls >= le {
        ls = 0.0;
        le = 1.0;
    }
    if rs >= re {
        rs = 0.0;
        re = 1.0;
    }
    Some((ls, le, rs, re))
}

/// A merge join's plan and cost (RP-366): each input sorted
/// (`cost_sort` of its scan), the inner rescanned or read through a
/// Material, as `initial_cost_mergejoin` and `final_cost_mergejoin` price
/// it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MergePlan {
    pub startup: f64,
    pub total: f64,
    /// The outer and inner Sort nodes' `(startup, total)`.
    pub outer_sort: (f64, f64),
    pub inner_sort: (f64, f64),
    /// The inner is read through a Material node, and its cost.
    pub material: Option<(f64, f64)>,
    /// The outer and inner inputs read presorted by their paths (an index
    /// scan in the key's order), no Sort over them: their `*_sort` is then
    /// that path's cost (RP-401).
    pub presorted: (bool, bool),
}

/// `initial_cost_mergejoin` + `final_cost_mergejoin` for `outer` merged with
/// `inner` on one clause or several (`extra`, each side's `key_ops` its
/// operators in all of them), both sorted from their scans on every key,
/// `scansel` being `mergejoinscansel`'s fractions of the first clause (outer
/// start, outer end, inner start, inner end) and `tuples` the clauses'
/// `approx_tuple_count`.
pub fn merge_join_sorted(
    outer: &JoinSide,
    inner: &JoinSide,
    scansel: (f64, f64, f64, f64),
    tuples: f64,
) -> MergePlan {
    merge_join_sorted_with(outer, inner, scansel, tuples, false)
}

/// [`merge_join_sorted`] for a Merge Anti Join (RP-1389) whose join
/// clauses are all merge clauses: `initial_cost_mergejoin` reads the
/// outer input whole (JOIN_ANTI), `scansel` being the inner's start and
/// end fractions, and `final_cost_mergejoin` sets `skip_mark_restore`, as
/// the executor stops at an outer row's first match -- nothing rescanned,
/// and no Material even over a Sort expected to spill. `tuples` is the
/// clauses' `approx_tuple_count` (their JOIN_INNER selectivity).
pub fn merge_anti_join_sorted(
    outer: &JoinSide,
    inner: &JoinSide,
    scansel: (f64, f64),
    tuples: f64,
) -> MergePlan {
    merge_join_sorted_with(outer, inner, (0.0, 1.0, scansel.0, scansel.1), tuples, true)
}

fn merge_join_sorted_with(
    outer: &JoinSide,
    inner: &JoinSide,
    scansel: (f64, f64, f64, f64),
    tuples: f64,
    skip_mark_restore: bool,
) -> MergePlan {
    let (outer_path_rows, inner_path_rows) = (outer.rows.max(1.0), inner.rows.max(1.0));
    let (os, oe, is, ie) = scansel;
    let outer_skip_rows = (outer_path_rows * os).round_ties_even();
    let inner_skip_rows = (inner_path_rows * is).round_ties_even();
    let outer_rows = clamp_row_est(outer_path_rows * oe);
    let inner_rows = clamp_row_est(inner_path_rows * ie);
    // Readjusted for the rounding above.
    let os = outer_skip_rows / outer_path_rows;
    let is = inner_skip_rows / inner_path_rows;
    let oe = outer_rows / outer_path_rows;
    let ie = inner_rows / inner_path_rows;
    let osort = cost_sort(
        outer.scan.1,
        outer_path_rows,
        outer.width.unwrap_or(0),
        None,
    );
    let isort = cost_sort(
        inner.scan.1,
        inner_path_rows,
        inner.width.unwrap_or(0),
        None,
    );
    let mut startup = osort.0 + (osort.1 - osort.0) * os;
    let mut run = (osort.1 - osort.0) * (oe - os);
    startup += isort.0 + (isort.1 - isort.0) * is;
    let inner_run_cost = (isort.1 - isort.0) * (ie - is);
    // `final_cost_mergejoin`.
    let rescanned = if inner.unique || skip_mark_restore {
        0.0
    } else {
        (tuples - inner_path_rows).max(0.0)
    };
    let rescanratio = 1.0 + rescanned / inner_rows;
    let bare = inner_run_cost * rescanratio;
    let mat = inner_run_cost + CPU_OPERATOR_COST * inner_rows * rescanratio;
    // A Material when cheaper, and always over a Sort expected to spill;
    // never where mark/restore is skipped.
    let spills = relation_byte_size(inner_path_rows, inner.width.unwrap_or(0)) > WORK_MEM_BYTES;
    let materialize = !skip_mark_restore && (mat < bare || spills);
    run += if materialize { mat } else { bare };
    // `cost_qual_eval` over every merge clause: each one's `=` and each
    // side's operators in them (RP-1239).
    let qual = clause_cost(outer, inner);
    startup += qual * (outer_skip_rows + inner_skip_rows * rescanratio);
    run += qual * ((outer_rows - outer_skip_rows) + (inner_rows - inner_skip_rows) * rescanratio);
    run = CPU_TUPLE_COST.mul_add(tuples, run);
    // A Material over the Sort: `cost_material`, two operator costs a
    // tuple over its input.
    let material =
        materialize.then_some((isort.0, isort.1 + 2.0 * CPU_OPERATOR_COST * inner_path_rows));
    MergePlan {
        startup,
        total: startup + run,
        outer_sort: osort,
        inner_sort: isort,
        material,
        presorted: (false, false),
    }
}

/// A nested loop rescanning `inner` for each outer row, the inner read
/// whole each time or, when `materialized`, once into a Material node
/// (`cost_material`: two operator costs a tuple, in memory) and rescanned
/// at one operator cost a tuple (`cost_rescan`). `initial_cost_nestloop` /
/// `final_cost_nestloop`: the join clause is evaluated for every pair.
/// `(startup, total)`.
pub fn nest_loop(outer: &JoinSide, inner: &JoinSide, materialized: bool) -> (f64, f64) {
    nest_loop_with(outer, inner, materialized, clause_cost(outer, inner))
}

/// `nest_loop` evaluating join quals costing `qual` a pair: none for a
/// join whose only clause an equivalence class with a constant replaced
/// (`generate_base_implied_equalities_const`).
fn nest_loop_with(outer: &JoinSide, inner: &JoinSide, materialized: bool, qual: f64) -> (f64, f64) {
    let (inner_startup, inner_total, rescan) = if materialized {
        let total = inner.scan.1 + 2.0 * CPU_OPERATOR_COST * inner.rows;
        (inner.scan.0, total, CPU_OPERATOR_COST * inner.rows)
    } else {
        (inner.scan.0, inner.scan.1, inner.scan.1)
    };
    let startup = outer.scan.0 + inner_startup;
    let mut run = outer.scan.1 - outer.scan.0;
    run += inner_total - inner_startup;
    if outer.rows > 1.0 {
        run = (outer.rows - 1.0).mul_add(rescan, run);
    }
    run = (CPU_TUPLE_COST + qual).mul_add(outer.rows * inner.rows, run);
    (startup, startup + run)
}

/// The nested loop `add_paths_to_joinrel` keeps for an inner join of two
/// unparameterized scans with no clause to hash or merge on (RP-329): its
/// outer side, whether its inner is a Material node, and its cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NestLoopPlan {
    pub b_outer: bool,
    pub materialized: bool,
    pub startup: f64,
    pub total: f64,
    /// The Material node's `(startup, total)`, when there is one.
    pub material: Option<(f64, f64)>,
    /// Its inner side is the [`ParamInner`] scan (RP-354).
    pub param: bool,
    /// That scan under a Memoize (`get_memoize_path`, RP-916): the
    /// Memoize's `(startup, total)`.
    pub memoize: Option<(f64, f64)>,
}

/// An inner side's index scan parameterized by the outer row (RP-354):
/// its `(startup, total)` and rows a scan, and the join quals still left
/// to check on each pair once its index qual is the scan's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamInner {
    pub startup: f64,
    pub total: f64,
    pub rows: f64,
    pub qual: f64,
    /// Its cache key, where a Memoize can cache it (`get_memoize_path`:
    /// every clause moved into it a two-operand operator whose outer
    /// operand's type hashes, none volatile, `enable_memoize` on).
    pub memo: Option<MemoKey>,
}

/// `populate_joinrel_with_paths` for `a` and `b` (each `(startup, total,
/// rows, width)`, a plain scan) joined by nothing a hash or merge join
/// can use: `a` outer then `b`, each `match_unsorted_outer`'s nested loop
/// over the inner's cheapest path and then over a Material of it
/// (`cost_material`, `cost_rescan`), every pair paying `qual`, the join
/// filters' cost a tuple; the cheapest `add_path` keeps (`set_cheapest`).
pub fn cheapest_nest_loop(
    a: (f64, f64, f64, i64),
    b: (f64, f64, f64, i64),
    qual: f64,
) -> NestLoopPlan {
    cheapest_nest_loop_semi(a, b, qual, [None, None])
}

/// [`cheapest_nest_loop`], or of a LEFT join (`left`, `a` its outer side),
/// where a side's index scan parameterized by the other's row may be the
/// inner (`param[0]` for `b` inner, `param[1]` for `a`): each is weighed
/// after the plain inner and before the Material of it, as
/// `match_unsorted_outer` tries `cheapest_parameterized_paths` (RP-354).
///
/// `qual_startup` is the join quals' `cost_qual_eval` startup (a hashed IN
/// list's table), which `final_cost_nestloop` adds to every path's startup
/// and total.
pub fn cheapest_nest_loop_param(
    a: (f64, f64, f64, i64),
    b: (f64, f64, f64, i64),
    qual: f64,
    qual_startup: f64,
    param: [Option<ParamInner>; 2],
    left: bool,
) -> NestLoopPlan {
    let orders: &[bool] = if left { &[false] } else { &[false, true] };
    nest_loop_paths_over(
        &[(a, b, qual)],
        [None, None],
        orders,
        &[param],
        qual_startup,
    )
    .1
}

/// [`cheapest_nest_loop`] where `a` or `b` may be `inner_unique` as the
/// inner side: `unique[0]` for `a` inner, `unique[1]` for `b`, each the
/// semi-join factors `(match fraction, match count)` (RP-369).
pub fn cheapest_nest_loop_semi(
    a: (f64, f64, f64, i64),
    b: (f64, f64, f64, i64),
    qual: f64,
    unique: [Option<(f64, f64)>; 2],
) -> NestLoopPlan {
    nest_loop_paths(a, b, qual, unique, &[false, true])
}

/// [`cheapest_nest_loop`] of a LEFT join, `a` its outer side: a nested
/// loop runs only with the nullable side inner (`match_unsorted_outer` is
/// never called for `JOIN_RIGHT`), so only `a` outer is weighed (RP-354).
pub fn cheapest_nest_loop_left(
    a: (f64, f64, f64, i64),
    b: (f64, f64, f64, i64),
    qual: f64,
) -> NestLoopPlan {
    nest_loop_paths(a, b, qual, [None, None], &[false])
}

/// [`cheapest_nest_loop_left`] whose nullable side `b` may be
/// `inner_unique` (`innerrel_is_unique` runs for `JOIN_LEFT` too), `unique`
/// its semi-join factors `(match fraction, match count)` (RP-1103).
pub fn cheapest_nest_loop_left_semi(
    a: (f64, f64, f64, i64),
    b: (f64, f64, f64, i64),
    qual: f64,
    unique: Option<(f64, f64)>,
) -> NestLoopPlan {
    nest_loop_paths(a, b, qual, [None, unique], &[false])
}

/// [`cheapest_nest_loop_left`] of an anti join (RP-908): `b`, the inner,
/// read until an outer row's first match, `factors` the join's
/// `(outer match fraction, match count)` (`compute_semi_anti_join_factors`).
pub fn cheapest_nest_loop_anti(
    a: (f64, f64, f64, i64),
    b: (f64, f64, f64, i64),
    qual: f64,
    factors: (f64, f64),
) -> NestLoopPlan {
    nest_loop_paths(a, b, qual, [None, Some(factors)], &[false])
}

/// The nested loop of an anti join whose inner is the nullable side's
/// index scan parameterized by the outer row (RP-1133): `outer` its
/// `(startup, total, rows)`, `inner` the scan's `(startup, total, rows)` a
/// probe. `final_cost_nestloop` for JOIN_ANTI with `has_indexed_join_quals`:
/// a matched outer row reads `2 / (match count + 1)` of the probe, an
/// unmatched one the cost of its first tuple; the join clause is the
/// index's, so no qual is left to check on a pair. No Memoize:
/// `inner_unique` is never proven for JOIN_ANTI, and `get_memoize_path`
/// refuses an anti join that is not. `factors` as
/// [`cheapest_nest_loop_anti`]'s. `(startup, total)`.
///
/// `indexed` is `has_indexed_join_quals`: false where a join clause moved
/// into the probe is no index qual (its `Filter`, RP-1465), so an
/// unmatched outer row reads the whole probe and is counted among the
/// tuples processed.
pub fn nest_loop_anti_param(
    outer: (f64, f64, f64),
    inner: (f64, f64, f64),
    factors: (f64, f64),
    indexed: bool,
) -> (f64, f64) {
    let outer = InPath::scan(outer.0, outer.1, outer.2, None);
    let mut inner = InPath::scan(inner.0, inner.1, inner.2, None);
    inner.indexed = true;
    nestloop_cost(&outer, &inner, Some(factors), indexed, 0.0)
}

fn nest_loop_paths(
    a: (f64, f64, f64, i64),
    b: (f64, f64, f64, i64),
    qual: f64,
    unique: [Option<(f64, f64)>; 2],
    orders: &[bool],
) -> NestLoopPlan {
    nest_loop_paths_with(a, b, qual, unique, orders, [None, None])
}

fn nest_loop_paths_with(
    a: (f64, f64, f64, i64),
    b: (f64, f64, f64, i64),
    qual: f64,
    unique: [Option<(f64, f64)>; 2],
    orders: &[bool],
    param: [Option<ParamInner>; 2],
) -> NestLoopPlan {
    nest_loop_paths_over(&[(a, b, qual)], unique, orders, &[param], 0.0).1
}

/// Two input relations of a join, each `(startup, total, rows, width)`,
/// and the cost a row of the join clauses between them.
pub type NestLoopPair = ((f64, f64, f64, i64), (f64, f64, f64, i64), f64);

/// [`cheapest_nest_loop`] over every pair of input relations that makes
/// one join relation (RP-354): `make_join_rel` calls
/// `add_paths_to_joinrel` for each pair `join_search_one_level` finds, in
/// its order, each `(a, b, qual)` weighed `a` outer then `b`, and every
/// path goes into the one relation's list, so the cheapest of them all is
/// kept (an earlier pair's path where two cost the same). Returns the
/// winning pair's index and its plan; `None` for no pairs.
pub fn cheapest_nest_loop_of(pairs: &[NestLoopPair]) -> Option<(usize, NestLoopPlan)> {
    if pairs.is_empty() {
        return None;
    }
    cheapest_nest_loop_of_param(pairs, &vec![[None, None]; pairs.len()])
}

/// [`cheapest_nest_loop_of`] where a pair's inner may be a base relation's
/// index scan parameterized by a relation of its outer side (RP-354):
/// `params[i]` is pair `i`'s, `[0]` with its `b` inner and `[1]` with its
/// `a`, each weighed as [`cheapest_nest_loop_param`] weighs one.
pub fn cheapest_nest_loop_of_param(
    pairs: &[NestLoopPair],
    params: &[[Option<ParamInner>; 2]],
) -> Option<(usize, NestLoopPlan)> {
    if pairs.is_empty() || params.len() != pairs.len() {
        return None;
    }
    Some(nest_loop_paths_over(
        pairs,
        [None, None],
        &[false, true],
        params,
        0.0,
    ))
}

fn nest_loop_paths_over(
    pairs: &[NestLoopPair],
    unique: [Option<(f64, f64)>; 2],
    orders: &[bool],
    params: &[[Option<ParamInner>; 2]],
    qual_startup: f64,
) -> (usize, NestLoopPlan) {
    let inputs: Vec<(NestLoopInput, NestLoopInput, f64)> = pairs
        .iter()
        .map(|&(a, b, qual)| (NestLoopInput::scan(a), NestLoopInput::scan(b), qual))
        .collect();
    let paths = nest_loop_pathlist_with(&inputs, unique, orders, params, qual_startup, false);
    let best = paths[0];
    (best.pair, best.plan)
}

/// One input relation of a [`nest_loop_pathlist`] pair: its paths'
/// `(startup, total)` in `add_path`'s order, the cheapest-total one's
/// index (`set_cheapest`), its rows and its width.
#[derive(Debug, Clone)]
pub struct NestLoopInput {
    pub paths: Vec<(f64, f64)>,
    pub cheapest: usize,
    pub rows: f64,
    pub width: i64,
}

impl NestLoopInput {
    /// A relation of one path, `(startup, total, rows, width)`.
    pub fn scan(e: (f64, f64, f64, i64)) -> NestLoopInput {
        NestLoopInput {
            paths: vec![(e.0, e.1)],
            cheapest: 0,
            rows: e.2,
            width: e.3,
        }
    }
}

/// A nested loop a join relation keeps (RP-919): the pair it was built
/// from, the outer relation's path it reads (an index into that input's
/// `paths`), and the plan.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NestLoopKept {
    pub pair: usize,
    pub outer_path: usize,
    pub plan: NestLoopPlan,
}

/// The paths one join relation keeps from nested loops over `pairs`, in
/// `add_path`'s order: `match_unsorted_outer` weighs every path of the
/// outer relation (`outerrel->pathlist`) over the inner's cheapest-total
/// path, its parameterized scan, a Memoize of that and a Material of the
/// cheapest. With `startup_counts` (`consider_startup`, a query whose
/// LIMIT makes `tuple_fraction` positive) a path cheaper to start stays
/// beside a cheaper one in total, so a relation keeps several (RP-919).
pub fn nest_loop_pathlist(
    pairs: &[(NestLoopInput, NestLoopInput, f64)],
    params: &[[Option<ParamInner>; 2]],
    startup_counts: bool,
) -> Option<Vec<NestLoopKept>> {
    if pairs.is_empty() || params.len() != pairs.len() {
        return None;
    }
    Some(nest_loop_pathlist_with(
        pairs,
        [None, None],
        &[false, true],
        params,
        0.0,
        startup_counts,
    ))
}

/// `set_cheapest` over `paths` (each `(startup, total)`): the index of
/// the cheapest in total; of two that cost the same, the earlier.
pub fn cheapest_total_of(paths: &[(f64, f64)]) -> Option<usize> {
    let cost = |p: &(f64, f64)| InPath::scan(p.0, p.1, 0.0, None);
    let mut best: Option<usize> = None;
    for (i, p) in paths.iter().enumerate() {
        match best {
            Some(b)
                if compare_path_costs(&cost(&paths[b]), &cost(p), false)
                    != std::cmp::Ordering::Greater => {}
            _ => best = Some(i),
        }
    }
    best
}

/// The path a LIMIT of `count` rows (after `offset`) reads least of
/// (`get_cheapest_fractional_path` over the Limit's paths,
/// `create_limit_path`'s costs): an index into `paths`, each `(startup,
/// total)` of a relation of `rows` rows.
pub fn limit_choice_of(paths: &[(f64, f64)], rows: f64, count: f64, offset: f64) -> Option<usize> {
    let choices: Vec<JoinChoice> = paths
        .iter()
        .enumerate()
        .map(|(i, &(startup, total))| JoinChoice {
            combo: i,
            method: JoinMethod::Other,
            startup,
            total,
            class: None,
            a_path: DEFAULT_INPUT,
            b_path: DEFAULT_INPUT,
            rows,
            rescan: (startup, total),
            req_outer: 0,
            memoized: false,
            hash: false,
        })
        .collect();
    limit_choice(&choices, rows, count, offset)
}

fn nest_loop_pathlist_with(
    pairs: &[(NestLoopInput, NestLoopInput, f64)],
    unique: [Option<(f64, f64)>; 2],
    orders: &[bool],
    params: &[[Option<ParamInner>; 2]],
    qual_startup: f64,
    startup_counts: bool,
) -> Vec<NestLoopKept> {
    let mut paths: Vec<JoinPath> = Vec::new();
    // Every path weighed, by its `combo`.
    let mut weighed: Vec<NestLoopKept> = Vec::new();
    for (pair, (a, b, qual)) in pairs.iter().enumerate() {
        let qual = *qual;
        for &b_outer in orders {
            let (o, i) = if b_outer { (b, a) } else { (a, b) };
            let (is, it) = i.paths[i.cheapest];
            let inner = InPath::scan(is, it, i.rows, None);
            let mat = material(&inner, i.width);
            let param_inner = params[pair][usize::from(b_outer)].map(|p| {
                let mut path = InPath::scan(p.startup, p.total, p.rows, None);
                path.indexed = true;
                (path, p.qual, p.memo)
            });
            // `get_memoize_path` over the parameterized scan, called once
            // per outer row; none for an outer relation of fewer than two
            // rows.
            let memoized = param_inner.as_ref().and_then(|(path, q, memo)| {
                let key = memo.as_ref().filter(|_| o.rows >= 2.0)?;
                Some((memoize(path, key, o.rows, i.width), *q))
            });
            for (outer_path, &(os, ot)) in o.paths.iter().enumerate() {
                let outer = InPath::scan(os, ot, o.rows, None);
                // Its inner: plain (0), materialised (1), the
                // parameterized index scan (2) or a Memoize of it (3).
                let mut inners: Vec<(usize, &InPath, f64)> = vec![(0, &inner, qual)];
                if let Some((path, q, _)) = &param_inner {
                    inners.push((2, path, *q));
                }
                if let Some((m, q)) = &memoized {
                    inners.push((3, m, *q));
                }
                inners.push((1, &mat, qual));
                for (kind, inner, qual) in inners {
                    let semi = unique[usize::from(!b_outer)];
                    let (startup, total) = nestloop_cost(&outer, inner, semi, false, qual);
                    let (startup, total) = (startup + qual_startup, total + qual_startup);
                    let materialized = kind == 1;
                    weighed.push(NestLoopKept {
                        pair,
                        outer_path,
                        plan: NestLoopPlan {
                            b_outer,
                            materialized,
                            startup,
                            total,
                            material: materialized.then_some((mat.startup, mat.total)),
                            param: kind >= 2,
                            memoize: (kind == 3)
                                .then(|| memoized.as_ref().map(|(m, _)| (m.startup, m.total)))
                                .flatten(),
                        },
                    });
                    add_path(
                        &mut paths,
                        JoinPath {
                            startup,
                            total,
                            keyed: false,
                            class: 0,
                            method: JoinMethod::Other,
                            combo: weighed.len() - 1,
                            a_path: DEFAULT_INPUT,
                            b_path: DEFAULT_INPUT,
                            rows: 0.0,
                            req_outer: 0,
                            memoized: false,
                            hash: false,
                            rescan: (startup, total),
                        },
                        startup_counts,
                    );
                }
            }
        }
    }
    paths.iter().map(|p| weighed[p.combo]).collect()
}

/// A merge join, each side read in key order -- by its `ordered` index scan
/// when `by_index`, else sorted from its cheapest scan: `(startup, total)`.
/// No statistics: the merge reads both inputs whole (`mergejoinscansel`).
pub fn merge_join(
    outer: &JoinSide,
    inner: &JoinSide,
    outer_by_index: bool,
    inner_by_index: bool,
) -> Option<(f64, f64)> {
    merge_join_qp(
        outer,
        inner,
        outer_by_index,
        inner_by_index,
        0.0,
        join_selectivity(outer, inner),
    )
}

/// `merge_join` evaluating join filters costing `qp` a tuple on each tuple
/// the merge clause passes (`final_cost_mergejoin`'s `qp_qual_cost` over
/// `mergejointuples`).
fn merge_join_qp(
    outer: &JoinSide,
    inner: &JoinSide,
    outer_by_index: bool,
    inner_by_index: bool,
    qp: f64,
    sel: f64,
) -> Option<(f64, f64)> {
    merge_join_scansel(
        outer,
        inner,
        (outer_by_index, inner_by_index),
        qp,
        sel,
        WHOLE,
    )
}

/// [`merge_join_qp`] reading `scansel`'s fractions of its inputs (outer
/// start, outer end, inner start, inner end; `mergejoinscansel`'s, RP-1059):
/// `initial_cost_mergejoin` charges each input's startup up to its start
/// fraction and its run between the two, and the clause on the rows read,
/// as [`merge_join_plan`] does.
fn merge_join_scansel(
    outer: &JoinSide,
    inner: &JoinSide,
    by_index: (bool, bool),
    qp: f64,
    sel: f64,
    scansel: (f64, f64, f64, f64),
) -> Option<(f64, f64)> {
    merge_join_scansel_material(outer, inner, by_index, qp, sel, scansel).map(|(s, t, _)| (s, t))
}

/// [`merge_join_scansel`] and whether the path reads its inner through a
/// Materialize (`final_cost_mergejoin`'s `materialize_inner`: when that
/// is the cheaper way to rescan it, or the only one).
fn merge_join_scansel_material(
    outer: &JoinSide,
    inner: &JoinSide,
    (outer_by_index, inner_by_index): (bool, bool),
    qp: f64,
    sel: f64,
    scansel: (f64, f64, f64, f64),
) -> Option<(f64, f64, bool)> {
    let input = |side: &JoinSide, by_index: bool| -> Option<(f64, f64)> {
        if by_index {
            side.ordered
        } else {
            Some(sort_cost(side.scan.1, side.rows))
        }
    };
    let (os, ot) = input(outer, outer_by_index)?;
    let (is, it) = input(inner, inner_by_index)?;
    // `approx_tuple_count`'s order: the selectivity first (RP-1297).
    let tuples = clamp_row_est(sel * outer.rows * inner.rows);
    // An inner side known unique skips mark and restore: nothing rescanned.
    let skip_mark_restore = inner.unique;
    let rescanned = if skip_mark_restore {
        0.0
    } else {
        (tuples - inner.rows).max(0.0)
    };
    let (mut startup, mut run, inner_run, outer_read, inner_read, skipped) = if scansel == WHOLE {
        (os + is, ot - os, it - is, outer.rows, inner.rows, 0.0)
    } else {
        let (osel, oe, isel, ie) = scansel;
        let (outer_path_rows, inner_path_rows) = (outer.rows.max(1.0), inner.rows.max(1.0));
        let outer_skip_rows = (outer_path_rows * osel).round_ties_even();
        let inner_skip_rows = (inner_path_rows * isel).round_ties_even();
        let outer_rows = clamp_row_est(outer_path_rows * oe);
        let inner_rows = clamp_row_est(inner_path_rows * ie);
        // Readjusted for the rounding above.
        let osel = outer_skip_rows / outer_path_rows;
        let isel = inner_skip_rows / inner_path_rows;
        let oe = outer_rows / outer_path_rows;
        let ie = inner_rows / inner_path_rows;
        let startup = os + (ot - os) * osel + is + (it - is) * isel;
        (
            startup,
            (ot - os) * (oe - osel),
            (it - is) * (ie - isel),
            outer_rows - outer_skip_rows,
            inner_rows - inner_skip_rows,
            outer_skip_rows + inner_skip_rows * (1.0 + rescanned / inner_rows),
        )
    };
    // The inner rows read, which rescans scale (`rescanratio`).
    let (inner_rows, mat_rows) = if scansel == WHOLE {
        (inner.rows.max(1.0), inner.rows)
    } else {
        let r = clamp_row_est(inner.rows.max(1.0) * scansel.3);
        (r, r)
    };
    let ratio = 1.0 + rescanned / inner_rows;
    let bare = inner_run * ratio;
    let materialized = inner_run + CPU_OPERATOR_COST * mat_rows * ratio;
    // An index scan supports mark and restore, a Sort too: over one, the
    // materialised inner is chosen only when cheaper. A join's output read
    // in its own order supports neither, and is always materialised.
    let materialize =
        !skip_mark_restore && (materialized < bare || (inner_by_index && !inner.markable));
    run += if materialize { materialized } else { bare };
    let qual = clause_cost(outer, inner);
    startup += qual * skipped;
    run += qual * (outer_read + inner_read * ratio);
    run += (CPU_TUPLE_COST + qp) * tuples;
    Some((startup, startup + run, materialize))
}

/// Whether a join of `a` and `b` on their keys, under an ORDER BY of the key
/// of `a` (or, for an inner join, either key -- they are one equivalence
/// class), is planned as a join already in that order rather than a Sort on
/// top. `left` is a LEFT join of `a` to `b`. `fraction` is the share of the
/// rows the plan is chosen for: a cursor's `cursor_tuple_fraction` (0.1),
/// so a plan is priced `startup + fraction * (total - startup)`
/// (`get_cheapest_fractional_path`); 1 for a whole result.
pub fn ordered_join_on_top(
    a: &JoinSide,
    b: &JoinSide,
    left: bool,
    order_on_a: bool,
    fraction: f64,
) -> bool {
    let rows = join_rows(a, b, left);
    let price = |(s, t): (f64, f64)| s + fraction * (t - s);
    // The cheapest join in total, which `create_ordered_paths` sorts, and
    // the cheapest already in the ORDER BY's order.
    let mut cheapest = (f64::INFINITY, f64::INFINITY);
    let mut ordered = f64::INFINITY;
    for (outer, inner, outer_is_a) in [(a, b, true), (b, a, false)] {
        let hash = hash_join(outer, inner);
        if hash.1 < cheapest.1 {
            cheapest = hash;
        }
        // `sort_inner_and_outer` sorts both sides; `match_unsorted_outer`
        // merges an outer already in order (an index scan) with the inner
        // sorted or read by its index. An explicitly sorted outer over an
        // inner index scan is never built.
        for (oi, ii) in [(false, false), (true, false), (true, true)] {
            let Some(merge) = merge_join(outer, inner, oi, ii) else {
                continue;
            };
            if merge.1 < cheapest.1 {
                cheapest = merge;
            }
            // A merge join's order is its outer key's: the ORDER BY's for
            // an inner join on either side; for a LEFT join only with `a`
            // outer and the ORDER BY on `a`'s key.
            if !left || (outer_is_a && order_on_a) {
                ordered = ordered.min(price(merge));
            }
        }
    }
    ordered <= price(sort_cost(cheapest.1, rows))
}

/// The plan PostgreSQL picks for a whole join of `a` (the left table) and
/// `b` on their keys, with no ORDER BY: the cheapest in total.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinMethod {
    /// A hash join probing with `a`'s rows in scan order, `b` hashed, and
    /// `b`'s key repeating (a unique one has one match a probe, in any
    /// order).
    HashOuterA,
    /// A merge join with `a` outer, each side read in key order -- by its
    /// index (`*_by_index`) or a Sort.
    MergeOuterA { a_by_index: bool, b_by_index: bool },
    /// An inner join with `b` outer: a hash join probing with `b`'s rows in
    /// scan order, `a` hashed.
    HashOuterB,
    /// An inner join with `b` outer: a merge join, each side in key order.
    MergeOuterB { a_by_index: bool, b_by_index: bool },
    /// An inner join with `b` outer: a nested loop, both sides in scan
    /// order.
    NestOuterB,
    /// A LEFT join with `b` outer: a hash right join probing with `b`'s
    /// rows in scan order, `a` hashed, and the `a` rows nothing matched
    /// last, in the hash table's order (`ExecScanHashTableForUnmatched`).
    HashRightB,
    /// A LEFT join with `b` outer: a merge right join, each side in key
    /// order, the `a` rows nothing matched in their key's place
    /// (`ExecMergeJoin`'s inner fill).
    MergeRightB { a_by_index: bool, b_by_index: bool },
    /// A FULL join: a hash full join probing with `a`'s rows in scan
    /// order, `b` hashed, each `a` row nothing matched in its place and the
    /// `b` rows nothing matched last, in the hash table's order.
    HashFullA,
    /// A FULL join: a hash full join probing with `b`'s rows, `a` hashed.
    HashFullB,
    /// A FULL join: a merge full join with `a` outer, each side in key
    /// order and the rows of either side nothing matched in their key's
    /// place (`ExecMergeJoin`'s outer and inner fill).
    MergeFullA { a_by_index: bool, b_by_index: bool },
    /// A FULL join: a merge full join with `b` outer.
    MergeFullB { a_by_index: bool, b_by_index: bool },
    /// A plan whose rows come in both sides' scan order, `a` outer: a
    /// nested loop, or a hash join on a unique `b`.
    Other,
}

impl JoinMethod {
    /// A merge join's two inputs, `a` then `b`: whether it reads each in
    /// its key's order already, with no Sort. `None` for any other method.
    pub fn merge_inputs(self) -> Option<(bool, bool)> {
        match self {
            JoinMethod::MergeOuterA {
                a_by_index,
                b_by_index,
            }
            | JoinMethod::MergeOuterB {
                a_by_index,
                b_by_index,
            }
            | JoinMethod::MergeRightB {
                a_by_index,
                b_by_index,
            }
            | JoinMethod::MergeFullA {
                a_by_index,
                b_by_index,
            }
            | JoinMethod::MergeFullB {
                a_by_index,
                b_by_index,
            } => Some((a_by_index, b_by_index)),
            _ => None,
        }
    }
}

/// One path `add_path` weighs: its `(startup, total)`, whether it comes
/// out in the join key's order (a merge join's pathkeys), and its plan.
#[derive(Debug, Clone, Copy)]
struct JoinPath {
    startup: f64,
    total: f64,
    keyed: bool,
    /// The equivalence class a keyed path is in the order of
    /// (`add_paths_on`); paths keyed on two classes have different
    /// pathkeys, which `add_path` never compares.
    class: usize,
    method: JoinMethod,
    combo: usize,
    /// The path of each input it reads (`RelPaths::paths`' index), or
    /// `DEFAULT_INPUT` where the input was a `JoinSide` alone.
    a_path: usize,
    b_path: usize,
    /// Its rows: the relation's, or fewer for a scan parameterized by an
    /// outer row (`ppi_rows`); 0 where every path of a relation is
    /// unparameterized and so has the same.
    rows: f64,
    /// The tables (a bit each) a parameterized path needs from an outer
    /// side (`PATH_REQ_OUTER`); 0 for none.
    req_outer: u32,
    /// What reading it again costs (`cost_rescan`): `(startup, total)`.
    rescan: (f64, f64),
    /// A nested loop whose inner is a Memoize of its parameterized scan
    /// (`get_memoize_path`).
    memoized: bool,
    /// A hash join: what tells one with `a` outer on a unique `b` from a
    /// nested loop, both `JoinMethod::Other`.
    hash: bool,
}

/// `JoinChoice::a_path` / `b_path` for a path built from a `JoinSide`
/// alone (`JoinRel::add_paths_on`), whose input paths are its cheapest.
pub const DEFAULT_INPUT: usize = usize::MAX;

/// `compare_path_costs_fuzzily`: which of `p1` and `p2` is cheaper in
/// total by more than `fuzz` (or, fuzzily equal there, in startup); when a
/// path's startup cost counts (`CONSIDER_PATH_STARTUP_COST`: its relation
/// weighs it, and it is not parameterized), a path cheaper in total but
/// dearer to start is `Different`, and both are kept.
fn fuzzy_cmp(p1: &JoinPath, p2: &JoinPath, fuzz: f64, startup_counts: bool) -> Ordering3 {
    let counts = |p: &JoinPath| startup_counts && p.req_outer == 0;
    if p1.total > p2.total * fuzz {
        if counts(p1) && p2.startup > p1.startup * fuzz {
            return Ordering3::Different;
        }
        return Ordering3::Better2;
    }
    if p2.total > p1.total * fuzz {
        if counts(p2) && p1.startup > p2.startup * fuzz {
            return Ordering3::Different;
        }
        return Ordering3::Better1;
    }
    if p1.startup > p2.startup * fuzz {
        return Ordering3::Better2;
    }
    if p2.startup > p1.startup * fuzz {
        return Ordering3::Better1;
    }
    Ordering3::Equal
}

#[derive(PartialEq)]
enum Ordering3 {
    Better1,
    Better2,
    Equal,
    Different,
}

/// `bms_subset_compare` of two table sets: `Equal`, `Better1` when `a` is
/// the proper subset, `Better2` when `b` is, else `Different`.
fn subset_compare(a: u32, b: u32) -> Ordering3 {
    if a == b {
        Ordering3::Equal
    } else if a & !b == 0 {
        Ordering3::Better1
    } else if b & !a == 0 {
        Ordering3::Better2
    } else {
        Ordering3::Different
    }
}

/// `add_path`: `new` joins the paths unless one there is as cheap (1%
/// fuzz), as well ordered, needs no more outer tables and returns no more
/// rows; and it pushes out any it beats on all of those. A parameterized
/// path's order counts for nothing.
fn add_path(paths: &mut Vec<JoinPath>, new: JoinPath, startup_counts: bool) {
    let mut accept = true;
    let keys_of = |p: &JoinPath| (p.req_outer == 0 && p.keyed).then_some(p.class);
    // The list is kept in total cost order, a new path after every one
    // that costs as little (`insert_at`).
    paths.retain(|old| {
        if !accept {
            return true;
        }
        let costs = fuzzy_cmp(&new, old, 1.01, startup_counts);
        if costs == Ordering3::Different {
            return true;
        }
        // Pathkeys: a keyed path's are better than none, and two keyed on
        // different classes are `PATHKEYS_DIFFERENT`: both stay.
        let keys = match (keys_of(&new), keys_of(old)) {
            (Some(_), None) => Ordering3::Better1,
            (None, Some(_)) => Ordering3::Better2,
            (Some(x), Some(y)) if x != y => return true,
            _ => Ordering3::Equal,
        };
        let outer = subset_compare(new.req_outer, old.req_outer);
        let new_at_most = matches!(outer, Ordering3::Equal | Ordering3::Better1);
        let old_at_most = matches!(outer, Ordering3::Equal | Ordering3::Better2);
        let mut remove_old = false;
        match costs {
            Ordering3::Equal => match keys {
                Ordering3::Better1 => {
                    if new_at_most && new.rows <= old.rows {
                        remove_old = true;
                    }
                }
                Ordering3::Better2 => {
                    if old_at_most && new.rows >= old.rows {
                        accept = false;
                    }
                }
                _ => match outer {
                    Ordering3::Equal => {
                        if new.rows < old.rows {
                            remove_old = true;
                        } else if new.rows > old.rows {
                            accept = false;
                        } else if fuzzy_cmp(&new, old, 1.000_000_000_1, startup_counts)
                            == Ordering3::Better1
                        {
                            remove_old = true;
                        } else {
                            accept = false;
                        }
                    }
                    Ordering3::Better1 if new.rows <= old.rows => remove_old = true,
                    Ordering3::Better2 if new.rows >= old.rows => accept = false,
                    _ => {}
                },
            },
            Ordering3::Better1 => {
                if keys != Ordering3::Better2 && new_at_most && new.rows <= old.rows {
                    remove_old = true;
                }
            }
            Ordering3::Better2 => {
                if keys != Ordering3::Better1 && old_at_most && new.rows >= old.rows {
                    accept = false;
                }
            }
            Ordering3::Different => {}
        }
        !remove_old
    });
    if accept {
        let at = paths
            .iter()
            .rposition(|old| new.total >= old.total)
            .map_or(0, |i| i + 1);
        paths.insert(at, new);
    }
}

/// `JoinMethod` for `a JOIN b` (`left`: a LEFT join, `a` its outer side).
/// `limit` is a LIMIT's rows (with its OFFSET), for which the plan is the
/// cheapest for that fraction of the join's rows
/// (`get_cheapest_fractional_path`); `None` for the whole result.
pub fn cheapest_join(a: &JoinSide, b: &JoinSide, left: bool, limit: Option<f64>) -> JoinMethod {
    choose_join(a, b, left, limit, true)
}

/// `JoinMethod` for `a FULL JOIN b` on one equality: a merge or hash full
/// join, either side outer (a FULL join is never a nested loop).
/// `mergeable`: the ON holds nothing but the equality; a merge full join
/// cannot apply a join filter (`select_mergejoin_clauses`).
pub fn cheapest_full_join(
    a: &JoinSide,
    b: &JoinSide,
    limit: Option<f64>,
    mergeable: bool,
) -> JoinMethod {
    let mut rel = JoinRel::new(limit.is_some());
    rel.add_full_paths(0, a, b, mergeable);
    rel.cheapest(limit, full_join_rows(a, b))
        .expect("a join has paths")
        .method
}

/// `cheapest_join` for an inner join left with no join clause, every
/// equality of its ON and WHERE in an equivalence class with a constant:
/// a nested loop over every pair of the two sides' rows, either side
/// outer.
pub fn cheapest_cross_join(a: &JoinSide, b: &JoinSide, limit: Option<f64>) -> JoinMethod {
    choose_join(a, b, false, limit, false)
}

/// `cheapest_join` for a LEFT join whose outer key a constant fixes: the
/// inner side gets the constant too (`reconsider_outer_join_clauses`), and
/// the ON's equality is implied by the two sides' quals, so it selects
/// every pair; a hash bucket's size stays the default's.
pub fn cheapest_implied_join(
    a: &JoinSide,
    b: &JoinSide,
    left: bool,
    limit: Option<f64>,
) -> JoinMethod {
    let implied = |s: &JoinSide| JoinSide {
        ndistinct: 1.0,
        default_ndistinct: true,
        unique: false,
        ..*s
    };
    choose_join(&implied(a), &implied(b), left, limit, true)
}

fn choose_join(
    a: &JoinSide,
    b: &JoinSide,
    left: bool,
    limit: Option<f64>,
    clause: bool,
) -> JoinMethod {
    // A join rel weighs startup costs only under a LIMIT
    // (`consider_startup`: a positive `tuple_fraction`).
    let mut rel = JoinRel::new(limit.is_some());
    rel.add_paths(0, a, b, left, clause);
    let rows = if clause {
        join_rows(a, b, left)
    } else {
        clamp_row_est(a.rows * b.rows)
    };
    rel.cheapest(limit, rows).expect("a join has paths").method
}

/// The path a join relation's planning picked (`JoinRel::cheapest`): which
/// pair of inputs it joins (the `combo` it was added under), how, and its
/// cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JoinChoice {
    pub combo: usize,
    pub method: JoinMethod,
    pub startup: f64,
    pub total: f64,
    /// The equivalence class whose order it comes out in, if any
    /// (`add_paths_on`'s class, `None` for a path in no order of use).
    pub class: Option<usize>,
    /// The path of each input it reads (`DEFAULT_INPUT`: the input's
    /// cheapest, or its cheapest in key order where the method reads it
    /// presorted).
    pub a_path: usize,
    pub b_path: usize,
    /// Its rows, and what reading it again costs (`cost_rescan`).
    pub rows: f64,
    pub rescan: (f64, f64),
    /// The tables (a bit each) it needs from an outer side; 0 for none.
    pub req_outer: u32,
    /// A nested loop whose inner is a Memoize of its parameterized scan.
    pub memoized: bool,
    /// A hash join (`JoinPath::hash`): what EXPLAIN tells a hash join with
    /// `a` outer on a unique `b` from a nested loop by.
    pub hash: bool,
}

impl JoinPath {
    fn choice(&self) -> JoinChoice {
        JoinChoice {
            combo: self.combo,
            method: self.method,
            startup: self.startup,
            total: self.total,
            class: self.keyed.then_some(self.class),
            a_path: self.a_path,
            b_path: self.b_path,
            rows: self.rows,
            rescan: self.rescan,
            req_outer: self.req_outer,
            memoized: self.memoized,
            hash: self.hash,
        }
    }
}

/// `JoinRel::add_paths_on`'s class for a join whose key order nothing above
/// it can use: no join clause still to come and no ORDER BY reads it.
pub const USELESS_KEYS: usize = usize::MAX;

/// The flag that marks an equivalence class's ascending order under a
/// descending ORDER BY on it: there the class's own id stands for the
/// query's (descending) order, which merge joins on it take
/// (`select_outer_pathkeys_for_merge`), and `asc_keys(c)` for the order a
/// forward index scan returns -- a different pathkey list, so `add_path`
/// keeps both (`build_index_paths` makes the forward and the backward scan).
pub const ASC_KEYS: usize = 1 << 22;

/// Class `class`'s ascending order under a descending ORDER BY on it.
pub fn asc_keys(class: usize) -> usize {
    class | ASC_KEYS
}

/// The flag that marks a backward index scan's order under a descending
/// ORDER BY whose NULLs are last: the scan's DESC NULLS FIRST is the right
/// direction for merging (`right_merge_direction` weighs the direction only)
/// but is not the ORDER BY's pathkey, so it is of use for merging only.
pub const BACK_KEYS: usize = 1 << 23;

/// Class `class`'s backward index scan under a DESC NULLS LAST ORDER BY.
pub fn back_keys(class: usize) -> usize {
    class | BACK_KEYS
}

/// A base table's scan parameterized by a table of the other side, as
/// [`JoinRel::add_paths_on`] reads it inside a nested loop (RP-1059).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbePath {
    pub path: InPath,
    /// The join's own clause is the one its index enforces, so the join
    /// checks none. A scan probed by another member of the clause's
    /// equivalence class leaves it a join filter (`create_nestloop_path`
    /// drops only the clauses it can move into the scan).
    pub enforces: bool,
}

/// One join relation's paths (`RelOptInfo::pathlist`), as `add_path` keeps
/// them across every pair of inputs it can be built from.
#[derive(Debug, Clone)]
pub struct JoinRel {
    paths: Vec<JoinPath>,
    startup_counts: bool,
    /// Added to the total of each path added from now on: the join filters
    /// the join evaluates on each of its rows (`qp_qual_cost`), which are
    /// the same for every path of one pair of inputs.
    extra: f64,
    /// The join filters' cost a tuple, for the paths `add_paths_general`
    /// adds: a nested loop evaluates them on every pair it reads
    /// (`final_cost_nestloop`'s `restrict_qual_cost`), a hash or merge join
    /// on each tuple its clause passes.
    filter: f64,
    /// The part of `filter` a scan parameterized by the clause's outer
    /// table takes into itself, its `Filter` (`join_clause_is_movable_into`,
    /// costed by `cost_index` and left out of the loop's
    /// `restrict_qual_cost` by `create_nestloop_path`), and whether the
    /// join still has quals of its own beside it (a LEFT join's ON
    /// restriction of its preserved side, a WHERE test delayed to it): then
    /// `has_indexed_join_quals` is false, and an `inner_unique` loop gets no
    /// Memoize (`get_memoize_path`) -- RP-1615.
    param_filter: (f64, bool),
    /// Each parameterization's rows, as the first pair of input paths to
    /// make it sized them (`ParamPathInfo::ppi_rows`).
    ppi_rows: Vec<(u32, f64)>,
    /// `add_paths_general` adds no hash join: the merge joins and nested
    /// loops a hash join priced elsewhere is weighed against (RP-377).
    no_hash: bool,
    /// `mergejoinscansel`'s fractions for the merge joins
    /// `add_paths_general` adds, `(a start, a end, b start, b end)`;
    /// both inputs read whole where it is not set (RP-401).
    scansel: (f64, f64, f64, f64),
    /// The join clause's selectivity for the paths `add_paths` and
    /// `add_full_paths` add next: `eqjoinsel` over the keys' statistics
    /// (RP-1059); where it is not set, the sides' distinct counts and null
    /// fractions give it (`join_selectivity`).
    sel: Option<f64>,
    /// The parameterized scans of `b` (read with `a` outer) and of `a`,
    /// each with its rows' width, for the nested loops `add_paths_on` adds
    /// next (RP-1059).
    probes: [(Vec<ProbePath>, i64); 2],
}

impl JoinRel {
    /// A relation whose `add_paths_general` adds no hash join path.
    pub fn without_hash(startup_counts: bool) -> JoinRel {
        JoinRel {
            no_hash: true,
            ..JoinRel::new(startup_counts)
        }
    }

    /// `startup_counts`: the query has a LIMIT (`consider_startup`).
    pub fn new(startup_counts: bool) -> JoinRel {
        JoinRel {
            paths: Vec::new(),
            startup_counts,
            extra: 0.0,
            filter: 0.0,
            param_filter: (0.0, false),
            ppi_rows: Vec::new(),
            no_hash: false,
            scansel: WHOLE,
            sel: None,
            probes: Default::default(),
        }
    }

    /// The parameterized scans of `b`, probed by `a`'s rows, and of `a`,
    /// probed by `b`'s, each with the width of its rows: the inners of
    /// nested loops `add_paths_on` weighs beside the unparameterized ones
    /// from now on. The path made of one names it by its place in its
    /// list, as the inner side's `JoinChoice::a_path` or `b_path`.
    pub fn set_probes(&mut self, probes: [(Vec<ProbePath>, i64); 2]) {
        self.probes = probes;
    }

    /// The join clause's selectivity the paths `add_paths` and
    /// `add_full_paths` add next are priced with (`eqjoinsel` over the
    /// keys' MCV lists, RP-1059).
    pub fn set_selectivity(&mut self, sel: Option<f64>) {
        self.sel = sel;
    }

    /// The join filters' cost the paths added next pay on top of their own
    /// (`final_cost_*join`'s `qp_qual_cost` over the join's rows).
    pub fn set_extra_cost(&mut self, extra: f64) {
        self.extra = extra;
    }

    /// The join filters the paths `add_paths_general` adds next evaluate:
    /// their cost a tuple (`cost_qual_eval`).
    pub fn set_filter_cost(&mut self, per_tuple: f64) {
        self.filter = per_tuple;
    }

    /// Of the filters [`JoinRel::set_filter_cost`] set, the cost a tuple of
    /// those a scan parameterized by the clause's outer table evaluates
    /// itself, already in that scan's cost, and whether the join keeps
    /// quals of its own beside them (RP-1615).
    pub fn set_param_filter(&mut self, moved_per_tuple: f64, join_quals: bool) {
        self.param_filter = (moved_per_tuple, join_quals);
    }

    /// `mergejoinscansel`'s fractions of its one clause, `(a start, a end,
    /// b start, b end)`, for the merge joins `add_paths_general` adds next.
    pub fn set_merge_scansel(&mut self, scansel: (f64, f64, f64, f64)) {
        self.scansel = scansel;
    }

    /// Whether the merge join `choice`, one of the paths `add_paths` (or
    /// `add_paths_on`) built from `a` and `b` (`left`: a LEFT join, `a`
    /// preserved) since the last `set_selectivity` and
    /// `set_merge_scansel`, reads its inner through a Materialize
    /// (`final_cost_mergejoin`'s `materialize_inner`), as that path was
    /// priced (RP-1059). `None` for any other method.
    pub fn merge_materializes(
        &self,
        choice: &JoinChoice,
        a: &JoinSide,
        b: &JoinSide,
        left: bool,
    ) -> Option<bool> {
        let (b_outer, outer_by_index, inner_by_index) = match choice.method {
            JoinMethod::MergeOuterA {
                a_by_index,
                b_by_index,
            } => (false, a_by_index, b_by_index),
            JoinMethod::MergeOuterB {
                a_by_index,
                b_by_index,
            }
            | JoinMethod::MergeRightB {
                a_by_index,
                b_by_index,
            } => (true, b_by_index, a_by_index),
            _ => return None,
        };
        let (outer, inner) = if b_outer { (b, a) } else { (a, b) };
        let sel = self.sel.unwrap_or_else(|| join_selectivity(outer, inner));
        merge_join_scansel_material(
            outer,
            inner,
            (outer_by_index, inner_by_index),
            0.0,
            sel,
            self.oriented_scansel(b_outer, left),
        )
        .map(|(_, _, m)| m)
    }

    /// Whether the nested loop `choice`, one of the paths `add_paths_on`
    /// built from `a` and `b` over an inner it does not probe, reads that
    /// inner through a Materialize. `None` for any other path.
    pub fn nest_materializes(
        &self,
        choice: &JoinChoice,
        a: &JoinSide,
        b: &JoinSide,
    ) -> Option<bool> {
        let (outer, inner) = match choice.method {
            JoinMethod::Other if !choice.hash => (a, b),
            JoinMethod::NestOuterB => (b, a),
            _ => return None,
        };
        if choice.a_path != DEFAULT_INPUT || choice.b_path != DEFAULT_INPUT {
            return None;
        }
        let total = |material| nest_loop(outer, inner, material).1 + self.extra;
        [false, true]
            .into_iter()
            .find(|m| total(*m) == choice.total)
    }

    /// The merge join `choice` (one of this relation's merge paths that
    /// `add_paths_general` built from `a` and `b`) as a plan: its inputs'
    /// costs, Sorts and Material (RP-401). `None` for any other method.
    /// A FULL one's (`add_full_paths_general`, RP-1297) reads both inputs
    /// whole, as it was priced.
    pub fn merge_plan(
        &self,
        choice: &JoinChoice,
        a: &RelPaths<'_>,
        b: &RelPaths<'_>,
        left: bool,
    ) -> Option<MergePlan> {
        let (b_outer, a_idx, b_idx) = match choice.method {
            JoinMethod::MergeOuterA {
                a_by_index,
                b_by_index,
            } => (false, a_by_index, b_by_index),
            JoinMethod::MergeFullA {
                a_by_index,
                b_by_index,
            } if self.scansel == WHOLE => (false, a_by_index, b_by_index),
            JoinMethod::MergeFullB {
                a_by_index,
                b_by_index,
            } if self.scansel == WHOLE => (true, a_by_index, b_by_index),
            JoinMethod::MergeOuterB {
                a_by_index,
                b_by_index,
            }
            | JoinMethod::MergeRightB {
                a_by_index,
                b_by_index,
            } => (true, a_by_index, b_by_index),
            _ => return None,
        };
        let (pa, pb) = (a.at(choice.a_path, a_idx), b.at(choice.b_path, b_idx));
        let scansel = self.oriented_scansel(b_outer, left);
        if b_outer {
            merge_join_plan(
                &pb,
                &pa,
                (b_idx, a_idx),
                scansel,
                self.filter,
                a.set.count_ones() == 1,
            )
        } else {
            merge_join_plan(
                &pa,
                &pb,
                (a_idx, b_idx),
                scansel,
                self.filter,
                b.set.count_ones() == 1,
            )
        }
    }

    /// The fractions with the outer side first; `initial_cost_mergejoin`
    /// reads an outer join's preserved side (`a`) whole.
    fn oriented_scansel(&self, b_outer: bool, left: bool) -> (f64, f64, f64, f64) {
        let (mut as_, mut ae, bs, be) = self.scansel;
        if left {
            as_ = 0.0;
            ae = 1.0;
        }
        if b_outer {
            (bs, be, as_, ae)
        } else {
            (as_, ae, bs, be)
        }
    }

    /// `add_paths_to_joinrel` for `a` joined to `b` (`left`: a LEFT join,
    /// `a` its preserved side), each side outer in turn
    /// (`populate_joinrel_with_paths`), under `combo`. `clause`: the join
    /// has an equality to hash or merge on.
    pub fn add_paths(
        &mut self,
        combo: usize,
        a: &JoinSide,
        b: &JoinSide,
        left: bool,
        clause: bool,
    ) {
        self.add_paths_on(combo, 0, a, b, left, clause);
    }

    /// `add_paths`, the join's clause in equivalence class `class`: its
    /// merge joins' output is in that class's order (`cheapest_keyed_on`).
    /// A relation built on clauses of several classes gives each its own.
    /// `USELESS_KEYS`: the order is of no use above this relation, and
    /// `truncate_useless_pathkeys` leaves its merge joins unordered.
    pub fn add_paths_on(
        &mut self,
        combo: usize,
        class: usize,
        a: &JoinSide,
        b: &JoinSide,
        left: bool,
        clause: bool,
    ) {
        let startup_counts = self.startup_counts;
        let extra = self.extra;
        let fixed_sel = self.sel;
        let scansels = [
            self.oriented_scansel(false, left),
            self.oriented_scansel(true, left),
        ];
        let sel_of =
            |o: &JoinSide, i: &JoinSide| fixed_sel.unwrap_or_else(|| join_selectivity(o, i));
        let paths = &mut self.paths;
        let probes = &self.probes;
        let useful = class != USELESS_KEYS;
        // Set while the hash joins are weighed (`JoinPath::hash`).
        let hashing = std::cell::Cell::new(false);
        // Set while a nested loop over a parameterized scan is: the inputs'
        // paths, and whether the scan is under a Memoize.
        let probing = std::cell::Cell::new((DEFAULT_INPUT, DEFAULT_INPUT, false));
        let mut consider = |(startup, total): (f64, f64), keyed: bool, method: JoinMethod| {
            add_path(
                paths,
                JoinPath {
                    startup,
                    total: total + extra,
                    keyed: keyed && useful,
                    class,
                    method,
                    combo,
                    a_path: probing.get().0,
                    b_path: probing.get().1,
                    rows: 0.0,
                    req_outer: 0,
                    memoized: probing.get().2,
                    hash: hashing.get(),
                    rescan: (startup, total + extra),
                },
                startup_counts,
            );
        };
        // `populate_joinrel_with_paths` builds `a` outer first, then `b`;
        // each `add_paths_to_joinrel` in turn tries merge joins over two
        // Sorts (`sort_inner_and_outer`), then nested loops and merge joins
        // over an outer already in order (`match_unsorted_outer`), then hash
        // joins. A LEFT join with `b` outer is a right join: a hash right
        // join returns the unmatched `a` rows last, in its hash table's
        // order; a merge right join in their key's place. A nested loop with
        // `a` outer emits its rows in both sides' scan order.
        for b_outer in [false, true] {
            let (outer, inner) = if b_outer { (b, a) } else { (a, b) };
            // A right join's rows are in no order: its null-extended ones break
            // the key's (`build_join_pathkeys`).
            let right = b_outer && left;
            let merge = |oi: bool, ii: bool| {
                if right {
                    JoinMethod::MergeRightB {
                        a_by_index: ii,
                        b_by_index: oi,
                    }
                } else if b_outer {
                    JoinMethod::MergeOuterB {
                        a_by_index: ii,
                        b_by_index: oi,
                    }
                } else {
                    JoinMethod::MergeOuterA {
                        a_by_index: oi,
                        b_by_index: ii,
                    }
                }
            };
            // `sort_inner_and_outer` sorts each side's cheapest path, unless
            // it is in the key's order already.
            let (os, is) = (outer.scan_ordered, inner.scan_ordered);
            if let Some(cost) = merge_join_scansel(
                outer,
                inner,
                (os, is),
                0.0,
                sel_of(outer, inner),
                scansels[usize::from(b_outer)],
            )
            .filter(|_| clause)
            {
                consider(cost, !right, merge(os, is));
            }
            let nest = if b_outer {
                JoinMethod::NestOuterB
            } else {
                JoinMethod::Other
            };
            // Under a LIMIT the outer's cheapest scan to start is a path of
            // its own, which nested loops and hash joins read too
            // (`match_unsorted_outer`, `hash_inner_and_outer`).
            let startup_outer =
                (startup_counts && outer.startup_scan != outer.scan).then_some(JoinSide {
                    scan: outer.startup_scan,
                    ..*outer
                });
            let outers: Vec<&JoinSide> = std::iter::once(outer)
                .chain(startup_outer.as_ref())
                .collect();
            // A right join cannot be a nested loop.
            if !right {
                let qual = if clause {
                    clause_cost(outer, inner)
                } else {
                    0.0
                };
                // The inner side unique (`inner_unique`): its semi-join
                // factors (`compute_semi_anti_join_factors`), the clause's
                // selectivity the share of outer rows that match, as
                // `eqjoinsel` reads the join's own type.
                let unique = inner.unique.then(|| {
                    let sel = sel_of(outer, inner);
                    (sel, inner.rows.max(1.0))
                });
                let (scans, width) = &probes[usize::from(b_outer)];
                for o in &outers {
                    consider(nest_loop_with(o, inner, false, qual), false, nest);
                    // Then each of the inner's parameterized scans, and a
                    // Memoize of it (`get_memoize_path`: an outer side of
                    // two rows or more).
                    let op = InPath::scan(o.scan.0, o.scan.1, o.rows, None);
                    for (i, probe) in scans.iter().enumerate() {
                        let ip = &probe.path;
                        let q = if probe.enforces { 0.0 } else { qual };
                        let ids = |memoized| {
                            if b_outer {
                                (i, DEFAULT_INPUT, memoized)
                            } else {
                                (DEFAULT_INPUT, i, memoized)
                            }
                        };
                        probing.set(ids(false));
                        let indexed = ip.indexed && probe.enforces;
                        consider(nestloop_cost(&op, ip, unique, indexed, q), false, nest);
                        if let Some(key) = ip.memo_key.filter(|_| outer.rows >= 2.0) {
                            let m = memoize(ip, &key, o.rows, *width);
                            probing.set(ids(true));
                            consider(nestloop_cost(&op, &m, unique, false, q), false, nest);
                        }
                    }
                    probing.set((DEFAULT_INPUT, DEFAULT_INPUT, false));
                    consider(nest_loop_with(o, inner, true, qual), false, nest);
                }
            }
            // Merge and hash joins need a join clause to join on.
            if !clause {
                continue;
            }
            for (oi, ii) in [(true, false), (true, true)] {
                if let Some(cost) = merge_join_scansel(
                    outer,
                    inner,
                    (oi, ii),
                    0.0,
                    sel_of(outer, inner),
                    scansels[usize::from(b_outer)],
                ) {
                    consider(cost, !right, merge(oi, ii));
                }
            }
            let hash = if right {
                JoinMethod::HashRightB
            } else if b_outer {
                JoinMethod::HashOuterB
            } else if b.unique {
                JoinMethod::Other
            } else {
                JoinMethod::HashOuterA
            };
            hashing.set(true);
            for o in &outers {
                consider(
                    hash_join_core(o, inner, 0.0, sel_of(o, inner), 1.0, &[], None),
                    false,
                    hash,
                );
            }
            hashing.set(false);
        }
    }

    /// `add_paths_to_joinrel` for `a FULL JOIN b` on its one equality, each
    /// side outer in turn: merge joins over two Sorts
    /// (`sort_inner_and_outer`), merge joins over an outer already in order
    /// (`match_unsorted_outer`, whose nested loops a FULL join cannot
    /// use), then hash joins. A merge full join's output is in no order an
    /// upper join can use: its NULL-extended rows break the key's order.
    /// `mergeable` false (a join filter besides the equality) leaves only
    /// the hash joins (`select_mergejoin_clauses`).
    pub fn add_full_paths(&mut self, combo: usize, a: &JoinSide, b: &JoinSide, mergeable: bool) {
        let startup_counts = self.startup_counts;
        let extra = self.extra;
        let fixed_sel = self.sel;
        let sel_of =
            |o: &JoinSide, i: &JoinSide| fixed_sel.unwrap_or_else(|| join_selectivity(o, i));
        let paths = &mut self.paths;
        let mut consider = |(startup, total): (f64, f64), method: JoinMethod| {
            add_path(
                paths,
                JoinPath {
                    startup,
                    total: total + extra,
                    keyed: false,
                    class: USELESS_KEYS,
                    method,
                    combo,
                    a_path: DEFAULT_INPUT,
                    b_path: DEFAULT_INPUT,
                    rows: 0.0,
                    req_outer: 0,
                    memoized: false,
                    hash: matches!(method, JoinMethod::HashFullA | JoinMethod::HashFullB),
                    rescan: (startup, total + extra),
                },
                startup_counts,
            );
        };
        for b_outer in [false, true] {
            let (outer, inner) = if b_outer { (b, a) } else { (a, b) };
            let merge = |oi: bool, ii: bool| {
                if b_outer {
                    JoinMethod::MergeFullB {
                        a_by_index: ii,
                        b_by_index: oi,
                    }
                } else {
                    JoinMethod::MergeFullA {
                        a_by_index: oi,
                        b_by_index: ii,
                    }
                }
            };
            let (os, is) = (outer.scan_ordered, inner.scan_ordered);
            if mergeable {
                if let Some(cost) = merge_join_qp(outer, inner, os, is, 0.0, sel_of(outer, inner)) {
                    consider(cost, merge(os, is));
                }
            }
            let startup_outer =
                (startup_counts && outer.startup_scan != outer.scan).then_some(JoinSide {
                    scan: outer.startup_scan,
                    ..*outer
                });
            let outers: Vec<&JoinSide> = std::iter::once(outer)
                .chain(startup_outer.as_ref())
                .collect();
            for (oi, ii) in [(true, false), (true, true)] {
                if !mergeable {
                    break;
                }
                if let Some(cost) = merge_join_qp(outer, inner, oi, ii, 0.0, sel_of(outer, inner)) {
                    consider(cost, merge(oi, ii));
                }
            }
            let hash = if b_outer {
                JoinMethod::HashFullB
            } else {
                JoinMethod::HashFullA
            };
            for o in &outers {
                consider(
                    hash_join_core(o, inner, 0.0, sel_of(o, inner), 1.0, &[], None),
                    hash,
                );
            }
        }
    }

    /// The cheapest path in the join key's order (a merge join's), which a
    /// merge join above on the same key reads unsorted
    /// (`get_cheapest_path_for_pathkeys`).
    pub fn cheapest_keyed(&self) -> Option<JoinChoice> {
        self.cheapest_keyed_on(0)
    }

    /// `cheapest_keyed` among the paths in equivalence class `class`'s
    /// order (`add_paths_on`).
    pub fn cheapest_keyed_on(&self, class: usize) -> Option<JoinChoice> {
        self.paths
            .iter()
            .filter(|p| p.keyed && p.class == class)
            .min_by(|p, q| {
                p.total
                    .total_cmp(&q.total)
                    .then(p.startup.total_cmp(&q.startup))
            })
            .map(JoinPath::choice)
    }

    /// `set_cheapest`: the cheapest in total, a tie to the cheaper startup;
    /// under a LIMIT of `limit` of the join's `rows`, any other path cheaper
    /// for that fraction (`get_cheapest_fractional_path`).
    pub fn cheapest(&self, limit: Option<f64>, rows: f64) -> Option<JoinChoice> {
        let total_cmp = |p: &JoinPath, q: &JoinPath| {
            p.total
                .total_cmp(&q.total)
                .then(p.startup.total_cmp(&q.startup))
        };
        let mut best = *self.paths.iter().min_by(|p, q| total_cmp(p, q))?;
        if let Some(limit) = limit {
            let fraction = if limit >= 1.0 && rows > 0.0 {
                limit / rows
            } else {
                limit
            };
            if fraction > 0.0 && fraction < 1.0 {
                let price = |p: &JoinPath| p.startup + fraction * (p.total - p.startup);
                for p in &self.paths {
                    if price(p) < price(&best) {
                        best = *p;
                    }
                }
            }
        }
        Some(best.choice())
    }
}

/// One path of a relation's pathlist, as a join above reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InPath {
    pub startup: f64,
    pub total: f64,
    /// The equivalence class whose order it comes out in, if that order is
    /// still of use (`truncate_useless_pathkeys`).
    pub class: Option<usize>,
    /// Its rows: its relation's, or fewer for a parameterized scan.
    pub rows: f64,
    /// The tables (a bit each) a parameterized scan needs from the outer
    /// side of a nested loop; 0 for a path that needs none.
    pub req_outer: u32,
    /// What reading it again costs (`cost_rescan`): `(startup, total)`.
    pub rescan: (f64, f64),
    /// A parameterized index or bitmap scan whose index quals are its join
    /// clause (`has_indexed_join_quals`, when that is the join's only
    /// clause).
    pub indexed: bool,
    /// For a parameterized scan, the outer side's key it is probed with: a
    /// Memoize's cache key (`get_memoize_path`).
    pub memo_key: Option<MemoKey>,
}

impl InPath {
    /// An unparameterized scan of `rows` rows, read again at the same
    /// cost (`cost_rescan`'s default).
    pub fn scan(startup: f64, total: f64, rows: f64, class: Option<usize>) -> InPath {
        InPath {
            startup,
            total,
            class,
            rows,
            req_outer: 0,
            rescan: (startup, total),
            indexed: false,
            memo_key: None,
        }
    }
}

/// A Memoize's cache key, the outer side's expressions, as
/// `estimate_num_groups` sees them: the Vars they read, all of one table
/// -- the product of their distinct counts (`get_variable_numdistinct`),
/// the largest of them, how many there are, and whether any is a default
/// -- and that table's tuples and rows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoKey {
    pub ndistinct: f64,
    pub max_ndistinct: f64,
    pub vars: u32,
    pub default: bool,
    pub tuples: f64,
    pub rel_rows: f64,
}

impl MemoKey {
    /// A key of one column, `ndistinct` values (`default`: the 200 of a
    /// column never analysed), of a table of `tuples` tuples and
    /// `rel_rows` rows.
    pub fn column(ndistinct: f64, default: bool, tuples: f64, rel_rows: f64) -> MemoKey {
        MemoKey {
            ndistinct,
            max_ndistinct: ndistinct,
            vars: 1,
            default,
            tuples,
            rel_rows,
        }
    }
}

/// A join's input relation with its whole pathlist (`RelOptInfo::pathlist`,
/// in total cost order) and `set_cheapest`'s picks, as
/// `add_paths_to_joinrel` reads it.
#[derive(Debug, Clone, Copy)]
pub struct RelPaths<'a> {
    /// Its statistics: rows, the join key's distinct count and uniqueness,
    /// width; its path costs are `paths`'.
    pub side: JoinSide,
    pub paths: &'a [InPath],
    pub cheapest_total: usize,
    pub cheapest_startup: usize,
    /// Its tables, a bit each.
    pub set: u32,
    /// The width of its rows (`reltarget->width`), which a Material or a
    /// Memoize over it stores.
    pub width: i64,
    /// A base table whose join key is unique: the join is
    /// `inner_unique` when it is the inner side (`innerrel_is_unique`).
    pub unique: bool,
    /// The table (a bit) whose column is this side's key in the join's
    /// clause: a scan of the other side parameterized by it is what
    /// enforces the clause in its index.
    pub key_table: u32,
}

/// `compare_path_costs` on total cost (startup breaking a tie), or on
/// startup cost (total breaking it).
fn compare_path_costs(p1: &InPath, p2: &InPath, by_startup: bool) -> std::cmp::Ordering {
    let (x1, y1, x2, y2) = if by_startup {
        (p1.startup, p1.total, p2.startup, p2.total)
    } else {
        (p1.total, p1.startup, p2.total, p2.startup)
    };
    x1.total_cmp(&x2).then(y1.total_cmp(&y2))
}

impl RelPaths<'_> {
    /// The relation read through its path `i`; `presorted`: that path is
    /// in the join key's order, which a merge join reads without a Sort.
    fn at(&self, i: usize, presorted: bool) -> JoinSide {
        let p = self.paths[i];
        JoinSide {
            rows: p.rows,
            scan: (p.startup, p.total),
            startup_scan: (p.startup, p.total),
            ordered: presorted.then_some((p.startup, p.total)),
            scan_ordered: presorted,
            ..self.side
        }
    }

    /// `get_cheapest_path_for_pathkeys`: the cheapest of its unparameterized
    /// paths in `class`'s order, by total cost or by startup, the first of
    /// equals.
    fn cheapest_in(&self, class: usize, by_startup: bool) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (i, p) in self.paths.iter().enumerate() {
            if let Some(b) = best {
                if compare_path_costs(&self.paths[b], p, by_startup) != std::cmp::Ordering::Greater
                {
                    continue;
                }
            }
            if p.class == Some(class) && p.req_outer == 0 {
                best = Some(i);
            }
        }
        best
    }

    /// Whether path `i` is in `class`'s order.
    fn sorted_on(&self, i: usize, class: Option<usize>) -> bool {
        class.is_some() && self.paths[i].class == class && self.paths[i].req_outer == 0
    }

    /// `generate_mergejoin_paths`' presorted inners for an outer path in
    /// order: the inner's cheapest path in `class`'s order by total cost,
    /// if it beats the cheapest-total path (when that is in order itself),
    /// then its cheapest by startup cost, if that is another path and beats
    /// the cheapest-total one on startup.
    fn presorted_inners(&self, class: usize, total_in_order: bool) -> Vec<usize> {
        let ict = self.cheapest_total;
        let (mut total_inner, startup_inner) = if total_in_order {
            (Some(ict), Some(ict))
        } else {
            (None, None)
        };
        let mut out = Vec::new();
        let beats = |ip: usize, c: Option<usize>, by_startup: bool| {
            c.is_none_or(|c| {
                compare_path_costs(&self.paths[ip], &self.paths[c], by_startup)
                    == std::cmp::Ordering::Less
            })
        };
        if let Some(ip) = self.cheapest_in(class, false) {
            if beats(ip, total_inner, false) {
                out.push(ip);
                total_inner = Some(ip);
            }
        }
        if let Some(ip) = self.cheapest_in(class, true) {
            if beats(ip, startup_inner, true) && Some(ip) != total_inner {
                out.push(ip);
            }
        }
        out
    }

    /// `cheapest_parameterized_paths`: the cheapest-total path, then every
    /// parameterized path in pathlist order.
    fn parameterized(&self) -> Vec<usize> {
        std::iter::once(self.cheapest_total)
            .chain((0..self.paths.len()).filter(|&i| self.paths[i].req_outer != 0))
            .collect()
    }
}

/// `relation_byte_size`: `tuples` rows of `width` bytes, each with a heap
/// tuple header (23, aligned to 24).
fn relation_byte_size(tuples: f64, width: i64) -> f64 {
    tuples * (maxalign(width.max(0) as u64) + 24) as f64
}

/// `work_mem` (4 MB) in bytes.
const WORK_MEM_BYTES: f64 = 4096.0 * 1024.0;

/// `cost_material` over `inner` (`width` bytes a row), with what a rescan
/// of it costs (`cost_rescan`): two operators a row stored, one a row
/// read again, and a page a block when it spills past `work_mem`.
pub fn material(inner: &InPath, width: i64) -> InPath {
    let nbytes = relation_byte_size(inner.rows, width);
    let spill = if nbytes > WORK_MEM_BYTES {
        (nbytes / 8192.0).ceil()
    } else {
        0.0
    };
    InPath {
        startup: inner.startup,
        total: inner.total + 2.0 * CPU_OPERATOR_COST * inner.rows + spill,
        class: inner.class,
        rows: inner.rows,
        req_outer: inner.req_outer,
        rescan: (0.0, CPU_OPERATOR_COST * inner.rows + spill),
        indexed: false,
        memo_key: None,
    }
}

/// `create_memoize_path` over the parameterized scan `inner` (`width`
/// bytes a row), called once per outer row (`calls`), with
/// `cost_memoize_rescan`'s rescan: the cache entries `hash_mem` holds, the
/// key's distinct values among the calls (`estimate_num_groups`, or every
/// call a new one when that estimate is a default), and from them the
/// share of rescans the cache answers and of entries it evicts.
fn memoize(inner: &InPath, key: &MemoKey, calls: f64, width: i64) -> InPath {
    let tuples = inner.rows;
    // `ExecEstimateCacheEntryOverheadBytes`: a MemoizeEntry (24) and a
    // MemoizeKey (24), and a MemoizeTuple (16) a row. PostgreSQL 15 leaves
    // the key itself out ("XXX we also store the cache key").
    let est_entry_bytes = relation_byte_size(tuples, width) + 24.0 + 24.0 + 16.0 * tuples;
    let est_cache_entries = (HASH_MEM_BYTES as f64 / est_entry_bytes).floor();
    let ndistinct = if key.default {
        calls
    } else {
        // Clamped to the table's tuples, or a tenth of them for several
        // Vars (though never below the largest Var's count).
        let mut clamp = key.tuples;
        if key.vars > 1 {
            clamp *= 0.1;
            if clamp < key.max_ndistinct {
                clamp = key.max_ndistinct.min(key.tuples);
            }
        }
        let mut reldistinct = key.ndistinct.min(clamp);
        if reldistinct > 0.0 && key.rel_rows < key.tuples {
            reldistinct *=
                1.0 - ((key.tuples - key.rel_rows) / key.tuples).powf(key.tuples / reldistinct);
        }
        let n = clamp_row_est(reldistinct).ceil();
        n.min(calls).max(1.0)
    };
    let held = est_cache_entries.min(ndistinct);
    let evict_ratio = 1.0 - held / ndistinct;
    // Each `a * b + c` within one C statement is one fused multiply-add, as
    // clang contracts it in PostgreSQL's arm64 build: unfused, a nested
    // loop totalling 8.415 printed 8.41 for its 8.42. The startup is two
    // statements, the product first, so it is not fused.
    let hit_ratio = (1.0 / ndistinct)
        .mul_add(held, -(ndistinct / calls))
        .max(0.0);
    let mut total = inner.total.mul_add(1.0 - hit_ratio, CPU_OPERATOR_COST);
    total = CPU_TUPLE_COST.mul_add(evict_ratio, total);
    total = (CPU_OPERATOR_COST / 10.0 * evict_ratio).mul_add(tuples, total);
    total += CPU_OPERATOR_COST.mul_add(tuples, CPU_TUPLE_COST);
    let startup = inner.startup * (1.0 - hit_ratio) + CPU_TUPLE_COST;
    InPath {
        startup: inner.startup + CPU_TUPLE_COST,
        total: inner.total + CPU_TUPLE_COST,
        class: None,
        rows: inner.rows,
        req_outer: inner.req_outer,
        rescan: (startup, total),
        indexed: false,
        memo_key: None,
    }
}

/// `initial_cost_nestloop` and `final_cost_nestloop` for `outer` rows each
/// rescanning `inner`: every rescan's startup, and its run -- all of it,
/// or, when the inner side is unique (`unique`: the semi-join factors'
/// match fraction and match count), the share a scan reads before its
/// first match, an unmatched outer row costing an indexed inner scan its
/// first tuple's share and any other inner scan all of it -- and
/// `cpu_tuple_cost` plus the join quals still to check (`qual`) on each
/// pair it reads. Each `run_cost += a * b` is a fused multiply-add, as
/// clang contracts PostgreSQL's (RP-354).
fn nestloop_cost(
    outer: &InPath,
    inner: &InPath,
    unique: Option<(f64, f64)>,
    indexed: bool,
    qual: f64,
) -> (f64, f64) {
    let (rescan_start, rescan_total) = inner.rescan;
    let startup = outer.startup + inner.startup;
    let mut run = outer.total - outer.startup;
    if outer.rows > 1.0 {
        run = (outer.rows - 1.0).mul_add(rescan_start, run);
    }
    let inner_run = inner.total - inner.startup;
    let inner_rescan_run = rescan_total - rescan_start;
    let outer_rows = outer.rows.max(1.0);
    let inner_rows = inner.rows.max(1.0);
    let ntuples = match unique {
        None => {
            run += inner_run;
            if outer.rows > 1.0 {
                run = (outer.rows - 1.0).mul_add(inner_rescan_run, run);
            }
            outer_rows * inner_rows
        }
        Some((match_frac, match_count)) => {
            let mut matched = (outer_rows * match_frac).round_ties_even();
            let mut unmatched = outer_rows - matched;
            let scan_frac = 2.0 / (match_count + 1.0);
            let mut ntuples = matched * inner_rows * scan_frac;
            if indexed {
                run = inner_run.mul_add(scan_frac, run);
                if matched > 1.0 {
                    run = ((matched - 1.0) * inner_rescan_run).mul_add(scan_frac, run);
                }
                run += unmatched * inner_rescan_run / inner_rows;
            } else {
                ntuples = unmatched.mul_add(inner_rows, ntuples);
                run += inner_run;
                if unmatched >= 1.0 {
                    unmatched -= 1.0;
                } else {
                    matched -= 1.0;
                }
                if matched > 0.0 {
                    run = (matched * inner_rescan_run).mul_add(scan_frac, run);
                }
                if unmatched > 0.0 {
                    run = unmatched.mul_add(inner_rescan_run, run);
                }
            }
            ntuples
        }
    };
    run = (CPU_TUPLE_COST + qual).mul_add(ntuples, run);
    (startup, startup + run)
}

/// What a hash join's own rescan costs (`cost_rescan`): with one batch,
/// the hash table is kept, so only its run again.
fn hash_rescan((startup, total): (f64, f64), inner: &JoinSide) -> (f64, f64) {
    let nbatch = inner.width.map_or(1, |w| hash_table_size(inner.rows, w).1);
    if nbatch == 1 {
        (0.0, total - startup)
    } else {
        (startup, total)
    }
}

impl JoinRel {
    /// `add_paths_to_joinrel` for `a` joined to `b` over their whole
    /// pathlists (`left`: a LEFT join, `a` preserved), each side outer in
    /// turn (`populate_joinrel_with_paths`), under `combo`, for a relation
    /// of `rows` rows:
    ///
    /// - `sort_inner_and_outer`: a merge join of the two cheapest-total
    ///   paths, each sorted unless it is in its key's order already;
    /// - `match_unsorted_outer`: for every outer path in pathlist order, a
    ///   nested loop over each of the inner's `cheapest_parameterized_paths`
    ///   that the outer side's tables can parameterize -- over a Memoize of
    ///   a parameterized one too -- and over a Material of its
    ///   cheapest-total path (none for a right join), in the outer path's
    ///   order; and, when the outer path is in its key's order, merge joins
    ///   with the inner's cheapest-total path sorted and with its cheapest
    ///   paths already in order (`generate_mergejoin_paths`);
    /// - `hash_inner_and_outer`: a hash join of the outer's cheapest-startup
    ///   path over the inner's cheapest-total one, then of every pair of
    ///   the two sides' `cheapest_parameterized_paths`.
    ///
    /// A path that still needs outer tables is built only where
    /// `param_source` (`param_source_rels`: the tables an outer join keeps
    /// from joining this relation directly) holds one of them, its rows the
    /// parameterization's (`get_joinrel_parampathinfo`). `a_class` /
    /// `b_class`: the equivalence class of each side's key, whose order a
    /// merge join reads presorted and leaves (the outer's; none for a right
    /// join, `build_join_pathkeys`). `useful`: whether an order is still of
    /// use above the new relation (`truncate_useless_pathkeys`). A join on
    /// several clauses sorts on all of them: no single class's order serves
    /// it. `desc_outer`: whether `a`'s or `b`'s key is a descending ORDER
    /// BY's own class (a key an outer join NULL-extends), which
    /// `select_outer_pathkeys_for_merge` gives the merge with that side
    /// outer in `sort_inner_and_outer`: both sides are then sorted
    /// descending, and an ascending presorted path serves neither.
    #[allow(clippy::too_many_arguments)]
    pub fn add_paths_general(
        &mut self,
        combo: usize,
        a_class: Option<usize>,
        b_class: Option<usize>,
        desc_outer: (bool, bool),
        useful: &dyn Fn(usize) -> bool,
        a: &RelPaths<'_>,
        b: &RelPaths<'_>,
        left: bool,
        rows: f64,
        param_source: u32,
    ) {
        let startup_counts = self.startup_counts;
        let no_hash = self.no_hash;
        let extra = self.extra;
        let qp = self.filter;
        let (moved, join_quals) = self.param_filter;
        let scansels = [
            self.oriented_scansel(false, left),
            self.oriented_scansel(true, left),
        ];
        let ppi = &mut self.ppi_rows;
        let paths = &mut self.paths;
        let multi = a.side.extra.n > 0;
        let (a_class, b_class) = if multi {
            (None, None)
        } else {
            (a_class, b_class)
        };
        // `get_joinrel_parampathinfo`: a parameterized path's rows, the
        // first pair of input paths to make that parameterization sizing it
        // (`get_parameterized_joinrel_size`: their rows through the join's
        // clauses), at most the relation's.
        let mut param_rows = |req: u32, (a_path, b_path): (usize, usize)| -> f64 {
            if req == 0 {
                return rows;
            }
            if let Some((_, r)) = ppi.iter().find(|(o, _)| *o == req) {
                return *r;
            }
            let (pa, pb) = (a.at(a_path, false), b.at(b_path, false));
            let r = join_rows(&pa, &pb, left).min(rows);
            ppi.push((req, r));
            r
        };
        let memo_flag = std::cell::Cell::new(false);
        // Set while the hash joins are weighed (`JoinPath::hash`).
        let hashing = std::cell::Cell::new(false);
        let mut consider = |(startup, total): (f64, f64),
                            order: Option<usize>,
                            method: JoinMethod,
                            ids: (usize, usize),
                            rescan: Option<(f64, f64)>,
                            req_outer: u32| {
            // A parameterized path's order counts for nothing.
            let order = order.filter(|c| useful(*c) && req_outer == 0);
            let path_rows = param_rows(req_outer, ids);
            add_path(
                paths,
                JoinPath {
                    startup,
                    total: total + extra,
                    keyed: order.is_some(),
                    class: order.unwrap_or(USELESS_KEYS),
                    method,
                    combo,
                    a_path: ids.0,
                    b_path: ids.1,
                    rows: path_rows,
                    req_outer,
                    memoized: memo_flag.get(),
                    hash: hashing.get(),
                    rescan: rescan.unwrap_or((startup, total + extra)),
                },
                startup_counts,
            );
        };
        // A path still needing outer tables is made only where some join
        // above cannot join those tables directly (`param_source_rels`).
        let sensible = |req: u32| req == 0 || req & param_source != 0;
        for b_outer in [false, true] {
            let (outer, inner, o_class, i_class) = if b_outer {
                (b, a, b_class, a_class)
            } else {
                (a, b, a_class, b_class)
            };
            let right = b_outer && left;
            let sel = scansels[usize::from(b_outer)];
            let ids = |o: usize, i: usize| if b_outer { (i, o) } else { (o, i) };
            let merge = |oi: bool, ii: bool| {
                if right {
                    JoinMethod::MergeRightB {
                        a_by_index: ii,
                        b_by_index: oi,
                    }
                } else if b_outer {
                    JoinMethod::MergeOuterB {
                        a_by_index: ii,
                        b_by_index: oi,
                    }
                } else {
                    JoinMethod::MergeOuterA {
                        a_by_index: oi,
                        b_by_index: ii,
                    }
                }
            };
            let merge_order = if right { None } else { o_class };
            let (oct, ict) = (outer.cheapest_total, inner.cheapest_total);
            // The inner side unique (`inner_unique`): its semi-join factors,
            // the join's selectivity the share of outer rows that match and
            // the inner relation's rows the matches each finds.
            let unique = (inner.unique && !right).then(|| {
                let sel = join_selectivity(&outer.side, &inner.side);
                (sel, (sel * inner.side.rows / sel).max(1.0))
            });
            // A presorted inner a merge join marks and restores: a base
            // table's index scan can; a join's output cannot, and is
            // materialised.
            let markable = inner.set.count_ones() == 1;
            // sort_inner_and_outer: the two cheapest-total paths.
            let desc = if b_outer { desc_outer.1 } else { desc_outer.0 };
            let (os, is) = if desc {
                (false, false)
            } else {
                (outer.sorted_on(oct, o_class), inner.sorted_on(ict, i_class))
            };
            if let Some(cost) = merge_join_full(
                &outer.at(oct, os),
                &inner.at(ict, is),
                (os, is),
                sel,
                qp,
                markable,
            ) {
                consider(cost, merge_order, merge(os, is), ids(oct, ict), None, 0);
            }
            // match_unsorted_outer.
            let nest = if b_outer {
                JoinMethod::NestOuterB
            } else {
                JoinMethod::Other
            };
            let qual = clause_cost(&outer.side, &inner.side) + qp;
            let mat = material(&inner.paths[ict], inner.width);
            let inner_params = inner.parameterized();
            for (oi, op) in outer.paths.iter().enumerate() {
                if op.req_outer & inner.set != 0 {
                    continue;
                }
                // `calc_nestloop_required_outer`: what the two paths need
                // that the outer side does not hold; such a path is made
                // where it is sensible, or where the inner needs the outer
                // side and another table too (`allow_star_schema_join`).
                let nest_req = |ip: &InPath| {
                    let req = (op.req_outer | ip.req_outer) & !outer.set;
                    let star = ip.req_outer & outer.set != 0 && ip.req_outer & !outer.set != 0;
                    (sensible(req) || star).then_some(req)
                };
                if !right {
                    for &ii in &inner_params {
                        let ip = &inner.paths[ii];
                        // An inner parameterized by the clause's outer table
                        // enforces the clause in its index: none left to
                        // check on each pair. One parameterized by another
                        // table of the class leaves the clause a join qual
                        // (`create_nestloop_path` moves only the clauses it
                        // can evaluate into it).
                        // The filters it takes into itself are its own
                        // cost (RP-1615).
                        let by_key = ip.req_outer != 0 && ip.req_outer == outer.key_table;
                        let (q, indexed) = if by_key {
                            (qp - moved, ip.indexed && qp == 0.0 && !join_quals)
                        } else {
                            (qual, false)
                        };
                        if let Some(req) = nest_req(ip) {
                            consider(
                                nestloop_cost(op, ip, unique, indexed, q),
                                op.class,
                                nest,
                                ids(oi, ii),
                                None,
                                req,
                            );
                        }
                        let memo = ip.memo_key.filter(|_| {
                            ip.req_outer != 0
                                && outer.side.rows >= 2.0
                                && !(unique.is_some()
                                    && (multi
                                        || join_quals
                                        || if by_key { qp - moved > 0.0 } else { qp > 0.0 }))
                        });
                        if let Some(key) = memo {
                            let m = memoize(ip, &key, op.rows, inner.width);
                            if let Some(req) = nest_req(&m) {
                                memo_flag.set(true);
                                consider(
                                    nestloop_cost(op, &m, unique, false, q),
                                    op.class,
                                    nest,
                                    ids(oi, ii),
                                    None,
                                    req,
                                );
                                memo_flag.set(false);
                            }
                        }
                    }
                    if let Some(req) = nest_req(&mat) {
                        consider(
                            nestloop_cost(op, &mat, unique, false, qual),
                            op.class,
                            nest,
                            ids(oi, ict),
                            None,
                            req,
                        );
                    }
                }
                // `generate_mergejoin_paths`; `calc_non_nestloop_required_outer`.
                // An outer path in the class's order, or in its ascending
                // order under a descending ORDER BY (a forward index scan):
                // the merge takes the outer's direction, its inner sorted or
                // presorted the same way (`find_mergeclauses_for_outer_pathkeys`,
                // `make_inner_pathkeys_for_merge`).
                let req = op.req_outer | inner.paths[ict].req_outer;
                let flagged = if o_class.is_some_and(|c| {
                    c != USELESS_KEYS && op.class == Some(back_keys(c & !ASC_KEYS))
                }) {
                    Some(back_keys as fn(usize) -> usize)
                } else if o_class.is_some_and(|c| op.class == Some(asc_keys(c))) {
                    Some(asc_keys as fn(usize) -> usize)
                } else if o_class.is_some_and(|c| {
                    c != USELESS_KEYS && c & ASC_KEYS != 0 && op.class == Some(c & !ASC_KEYS)
                }) {
                    // Under `Search::merge_asc` a DESC (NULLS FIRST) ORDER
                    // BY's backward index scan is in the query's order: a
                    // merge with it outer runs descending, its inner sorted
                    // so, and leaves the query's order
                    // (`match_unsorted_outer` follows the outer's pathkeys).
                    Some((|c| c) as fn(usize) -> usize)
                } else {
                    None
                };
                let asc = flagged.is_some() && op.req_outer == 0;
                if !sensible(req) || !(asc || outer.sorted_on(oi, o_class)) {
                    continue;
                }
                let (o_order, i_order) = match flagged {
                    Some(flag) if asc => (
                        o_class.map(|c| flag(c & !ASC_KEYS)), // under `Search::merge_asc`
                        i_class.map(|c| flag(c & !ASC_KEYS)),
                    ),
                    _ => (o_class, i_class),
                };
                let merge_order = if right { None } else { o_order };
                let is = if asc {
                    inner.sorted_on(ict, i_order)
                } else {
                    is
                };
                let o = outer.at(oi, true);
                if let Some(cost) =
                    merge_join_full(&o, &inner.at(ict, is), (true, is), sel, qp, markable)
                {
                    consider(cost, merge_order, merge(true, is), ids(oi, ict), None, req);
                }
                let Some(ic) = i_order else { continue };
                for ip in inner.presorted_inners(ic, is) {
                    if let Some(cost) =
                        merge_join_full(&o, &inner.at(ip, true), (true, true), sel, qp, markable)
                    {
                        consider(cost, merge_order, merge(true, true), ids(oi, ip), None, req);
                    }
                }
            }
            // hash_inner_and_outer: the outer's cheapest-startup path over
            // the inner's cheapest-total, then every pair of the two sides'
            // `cheapest_parameterized_paths`.
            let hash = if right {
                JoinMethod::HashRightB
            } else if b_outer {
                JoinMethod::HashOuterB
            } else if b.side.unique {
                JoinMethod::Other
            } else {
                JoinMethod::HashOuterA
            };
            if no_hash {
                continue;
            }
            let cso = outer.cheapest_startup;
            let mut pairs = vec![(cso, ict)];
            for &o in &outer.parameterized() {
                if outer.paths[o].req_outer & inner.set != 0 {
                    continue;
                }
                for &i in &inner.parameterized() {
                    if inner.paths[i].req_outer & outer.set != 0 || (o, i) == (cso, ict) {
                        continue;
                    }
                    pairs.push((o, i));
                }
            }
            for (o, i) in pairs {
                let req = outer.paths[o].req_outer | inner.paths[i].req_outer;
                if !sensible(req) {
                    continue;
                }
                let isd = inner.at(i, false);
                let cost = hash_join_qp(&outer.at(o, false), &isd, qp);
                let rescan = hash_rescan((cost.0, cost.1 + extra), &isd);
                hashing.set(true);
                consider(cost, None, hash, ids(o, i), Some(rescan), req);
                hashing.set(false);
            }
        }
    }

    /// [`JoinRel::add_paths_general`] for `a FULL JOIN b` on its one
    /// equality: merge joins (`sort_inner_and_outer`, then each outer path
    /// already in its key's order with the inner sorted or presorted) and
    /// hash joins, never a nested loop; the output is in no order. With
    /// `join_filter`, the cost a tuple and the selectivity of the ON's
    /// other conjuncts, only the hash joins: a merge full join cannot
    /// apply them (`select_mergejoin_clauses`, RP-1240). `clause_sel` is
    /// the join clause's `eqjoinsel` over the keys' statistics, MCV lists
    /// matched (RP-1356), which every path's `approx_tuple_count` takes:
    /// the hash join's tuples, and the merge join's with what it rescans
    /// of an inner key repeated; `None` prices it without them.
    #[allow(clippy::too_many_arguments)]
    pub fn add_full_paths_general(
        &mut self,
        combo: usize,
        a_class: Option<usize>,
        b_class: Option<usize>,
        a: &RelPaths<'_>,
        b: &RelPaths<'_>,
        rows: f64,
        join_filter: Option<(f64, f64)>,
        clause_sel: Option<f64>,
    ) {
        let mergeable = join_filter.is_none();
        let (qp, filter_sel) = join_filter.unwrap_or((0.0, 1.0));
        let startup_counts = self.startup_counts;
        let extra = self.extra;
        let paths = &mut self.paths;
        let mut consider = |(startup, total): (f64, f64),
                            method: JoinMethod,
                            (a_path, b_path): (usize, usize),
                            rescan: Option<(f64, f64)>| {
            add_path(
                paths,
                JoinPath {
                    startup,
                    total: total + extra,
                    keyed: false,
                    class: USELESS_KEYS,
                    method,
                    combo,
                    a_path,
                    b_path,
                    rows,
                    req_outer: 0,
                    memoized: false,
                    hash: matches!(method, JoinMethod::HashFullA | JoinMethod::HashFullB),
                    rescan: rescan.unwrap_or((startup, total + extra)),
                },
                startup_counts,
            );
        };
        for b_outer in [false, true] {
            let (outer, inner, o_class, i_class) = if b_outer {
                (b, a, b_class, a_class)
            } else {
                (a, b, a_class, b_class)
            };
            let ids = |o: usize, i: usize| if b_outer { (i, o) } else { (o, i) };
            let merge = |oi: bool, ii: bool| {
                if b_outer {
                    JoinMethod::MergeFullB {
                        a_by_index: ii,
                        b_by_index: oi,
                    }
                } else {
                    JoinMethod::MergeFullA {
                        a_by_index: oi,
                        b_by_index: ii,
                    }
                }
            };
            let (oct, ict) = (outer.cheapest_total, inner.cheapest_total);
            let (os, is) = (outer.sorted_on(oct, o_class), inner.sorted_on(ict, i_class));
            // `approx_tuple_count`'s clause selectivity, the same for
            // every path of the pair.
            let sel =
                |o: &JoinSide, i: &JoinSide| clause_sel.unwrap_or_else(|| join_selectivity(o, i));
            let merge_cost = |o: &JoinSide, i: &JoinSide, ob: bool, ib: bool| {
                merge_join_qp(o, i, ob, ib, 0.0, sel(o, i))
            };
            if mergeable {
                if let Some(cost) = merge_cost(&outer.at(oct, os), &inner.at(ict, is), os, is) {
                    consider(cost, merge(os, is), ids(oct, ict), None);
                }
            }
            for oi in 0..outer.paths.len() {
                if !mergeable {
                    break;
                }
                if outer.paths[oi].req_outer != 0 || !outer.sorted_on(oi, o_class) {
                    continue;
                }
                let o = outer.at(oi, true);
                if let Some(cost) = merge_cost(&o, &inner.at(ict, is), true, is) {
                    consider(cost, merge(true, is), ids(oi, ict), None);
                }
                let Some(ic) = i_class else { continue };
                for ip in inner.presorted_inners(ic, is) {
                    if let Some(cost) = merge_cost(&o, &inner.at(ip, true), true, true) {
                        consider(cost, merge(true, true), ids(oi, ip), None);
                    }
                }
            }
            let hash = if b_outer {
                JoinMethod::HashFullB
            } else {
                JoinMethod::HashFullA
            };
            let cso = outer.cheapest_startup;
            let i = inner.at(ict, false);
            for o in std::iter::once(cso).chain((oct != cso).then_some(oct)) {
                let o_side = outer.at(o, false);
                let cost = hash_join_core(&o_side, &i, qp, sel(&o_side, &i), filter_sel, &[], None);
                let rescan = hash_rescan((cost.0, cost.1 + extra), &i);
                consider(cost, hash, ids(o, ict), Some(rescan));
            }
        }
    }

    /// The relation's paths in `add_path`'s order (by total cost), each as
    /// the plan it is.
    pub fn pathlist(&self) -> Vec<JoinChoice> {
        self.paths.iter().map(JoinPath::choice).collect()
    }

    /// `set_cheapest`: the indexes in `pathlist` of the cheapest-total
    /// unparameterized path and the cheapest-startup one; of two that cost
    /// the same, the earlier, unless the later is in an order and the
    /// earlier in none.
    pub fn set_cheapest(&self) -> Option<(usize, usize)> {
        let cost = |j: usize| InPath::scan(self.paths[j].startup, self.paths[j].total, 0.0, None);
        let mut best: Option<(usize, usize)> = None;
        for (i, p) in self.paths.iter().enumerate() {
            if p.req_outer != 0 {
                continue;
            }
            let Some((mut total, mut startup)) = best else {
                best = Some((i, i));
                continue;
            };
            let better_keys = |j: usize| !self.paths[j].keyed && p.keyed;
            let cmp = compare_path_costs(&cost(startup), &cost(i), true);
            if cmp == std::cmp::Ordering::Greater
                || (cmp == std::cmp::Ordering::Equal && better_keys(startup))
            {
                startup = i;
            }
            let cmp = compare_path_costs(&cost(total), &cost(i), false);
            if cmp == std::cmp::Ordering::Greater
                || (cmp == std::cmp::Ordering::Equal && better_keys(total))
            {
                total = i;
            }
            best = Some((total, startup));
        }
        best
    }
}

/// A relation joined with no join clause (RP-1521): its one path, the
/// width of its rows, and whether its path keeps its own output
/// (`ExecMaterializesOutput`), which no Material is then put over.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrossRel {
    pub path: InPath,
    pub width: i64,
    pub materializes: bool,
}

impl CrossRel {
    /// `cost_functionscan` with no quals: the calls (`call_cost`) are paid
    /// once, at startup, as the scan runs them to completion into a
    /// tuplestore, which a rescan reads again (`cost_rescan`).
    pub fn function_scan(call_cost: f64, rows: f64, width: i64) -> CrossRel {
        let total = call_cost + CPU_TUPLE_COST * rows;
        let mut path = InPath::scan(call_cost, total, rows, None);
        path.rescan = (0.0, total - call_cost);
        CrossRel {
            path,
            width,
            materializes: true,
        }
    }

    /// `cost_valuesscan` with no quals: an operator and a tuple a row.
    pub fn values_scan(rows: f64, width: i64) -> CrossRel {
        let total = (CPU_OPERATOR_COST + CPU_TUPLE_COST) * rows;
        CrossRel {
            path: InPath::scan(0.0, total, rows, None),
            width,
            materializes: false,
        }
    }
}

/// `rels` (in FROM order) in the order the nested loops of PostgreSQL's
/// plan read them, outermost first: `standard_join_search` over relations
/// no clause joins. At each level every relation of the level below is
/// joined to each base relation it does not hold
/// (`make_rels_by_clauseless_joins`; with no join clause there are no
/// bushy pairs), each side outer in turn, over the inner's path and then
/// over a Material of it (`match_unsorted_outer`).
///
/// Each relation keeps one path, whatever the query's `tuple_fraction`:
/// none has pathkeys, and every way to nest the same relations starts at
/// the sum of their startup costs, a Material at its input's. So neither a
/// LIMIT nor a cursor changes the order.
pub fn cross_join_order(rels: &[CrossRel]) -> Vec<usize> {
    struct Rel {
        set: u32,
        order: Vec<usize>,
        rel: CrossRel,
    }
    /// A relation being built: its tables, its paths, and the two sides
    /// (the level below's index, the base relation's) of each way to.
    struct Building {
        set: u32,
        paths: JoinRel,
        sides: Vec<(usize, usize)>,
    }
    let base: Vec<Rel> = rels
        .iter()
        .enumerate()
        .map(|(i, &rel)| Rel {
            set: 1 << i,
            order: vec![i],
            rel,
        })
        .collect();
    let mut below: Vec<Rel> = Vec::new();
    for level in 2..=base.len() {
        let old: &[Rel] = if level == 2 { &base } else { &below };
        let mut built: Vec<Building> = Vec::new();
        for (o, a) in old.iter().enumerate() {
            for (i, b) in base.iter().enumerate() {
                if a.set & b.set != 0 {
                    continue;
                }
                let set = a.set | b.set;
                let at = built.iter().position(|r| r.set == set).unwrap_or_else(|| {
                    built.push(Building {
                        set,
                        paths: JoinRel::new(false),
                        sides: Vec::new(),
                    });
                    built.len() - 1
                });
                let new = &mut built[at];
                new.sides.push((o, i));
                let combo = new.sides.len() - 1;
                new.paths.add_cross_paths(combo, &a.rel, &b.rel);
            }
        }
        let next = built
            .into_iter()
            .filter_map(|new| {
                let (cheapest, _) = new.paths.set_cheapest()?;
                let p = new.paths.paths[cheapest];
                let (o, i) = new.sides[p.combo];
                let (mut outer, mut inner) = (&old[o], &base[i]);
                if p.method == JoinMethod::NestOuterB {
                    std::mem::swap(&mut outer, &mut inner);
                }
                Some(Rel {
                    set: new.set,
                    order: [&outer.order[..], &inner.order[..]].concat(),
                    rel: CrossRel {
                        path: InPath::scan(p.startup, p.total, p.rows, None),
                        width: outer.rel.width + inner.rel.width,
                        materializes: false,
                    },
                })
            })
            .collect();
        below = next;
    }
    match below.pop() {
        Some(all) => all.order,
        None => (0..rels.len()).collect(),
    }
}

impl JoinRel {
    /// The nested loops of `a` and `b`, each side outer in turn, with no
    /// join clause (see [`cross_join_order`]).
    fn add_cross_paths(&mut self, combo: usize, a: &CrossRel, b: &CrossRel) {
        let rows = clamp_row_est(a.path.rows * b.path.rows);
        for (outer, inner, method) in [(a, b, JoinMethod::Other), (b, a, JoinMethod::NestOuterB)] {
            let mat = (!inner.materializes).then(|| material(&inner.path, inner.width));
            for inner in std::iter::once(&inner.path).chain(mat.as_ref()) {
                let (startup, total) = nestloop_cost(&outer.path, inner, None, false, 0.0);
                add_path(
                    &mut self.paths,
                    JoinPath {
                        startup,
                        total,
                        keyed: false,
                        class: USELESS_KEYS,
                        method,
                        combo,
                        a_path: DEFAULT_INPUT,
                        b_path: DEFAULT_INPUT,
                        rows,
                        req_outer: 0,
                        memoized: false,
                        hash: false,
                        rescan: (startup, total),
                    },
                    self.startup_counts,
                );
            }
        }
    }
}

#[cfg(test)]
mod cross_tests {
    use super::{cross_join_order, CrossRel};

    fn series(rows: f64) -> CrossRel {
        CrossRel::function_scan(0.0025, rows, 4)
    }

    fn values(rows: f64) -> CrossRel {
        CrossRel::values_scan(rows, 4)
    }

    // Each order is that of PostgreSQL 15.20's plan (RP-1521).

    #[test]
    fn the_smaller_function_is_outermost() {
        assert_eq!(cross_join_order(&[series(3.0), series(2.0)]), [1, 0]);
        assert_eq!(cross_join_order(&[series(2.0), series(3.0)]), [0, 1]);
        assert_eq!(cross_join_order(&[series(2.0), series(2.0)]), [0, 1]);
    }

    #[test]
    fn a_materialized_values_list_is_the_inner_side() {
        // Of two VALUES lists the longer is outermost.
        assert_eq!(cross_join_order(&[values(2.0), values(3.0)]), [1, 0]);
        assert_eq!(cross_join_order(&[values(3.0), values(2.0)]), [0, 1]);
        assert_eq!(cross_join_order(&[values(3.0), series(2.0)]), [1, 0]);
        assert_eq!(cross_join_order(&[series(3.0), values(2.0)]), [0, 1]);
        assert_eq!(
            cross_join_order(&[series(2.0), values(3.0), series(2.0)]),
            [0, 2, 1]
        );
    }

    #[test]
    fn three_and_four_functions_are_searched() {
        let order =
            |rows: &[f64]| cross_join_order(&rows.iter().map(|&r| series(r)).collect::<Vec<_>>());
        assert_eq!(order(&[3.0, 2.0, 4.0]), [2, 1, 0]);
        assert_eq!(order(&[4.0, 3.0, 2.0]), [0, 2, 1]);
        assert_eq!(order(&[2.0, 2.0, 2.0]), [2, 0, 1]);
        assert_eq!(order(&[500.0, 400.0, 3.0]), [0, 2, 1]);
        assert_eq!(order(&[3.0, 2.0, 2.0, 4.0]), [3, 0, 1, 2]);
    }
}

/// A base table's pathlist from its candidate scans, in the order its
/// scans are built: each put in by `add_path` (`startup_counts`: under a
/// LIMIT). The candidates' indexes that survive, in pathlist order, and
/// the positions in that list of the cheapest-total and cheapest-startup
/// unparameterized ones (`set_cheapest`).
pub fn base_pathlist(cands: &[InPath], startup_counts: bool) -> Option<(Vec<usize>, usize, usize)> {
    let mut rel = JoinRel::new(startup_counts);
    for (i, c) in cands.iter().enumerate() {
        add_path(
            &mut rel.paths,
            JoinPath {
                startup: c.startup,
                total: c.total,
                keyed: c.class.is_some(),
                class: c.class.unwrap_or(USELESS_KEYS),
                method: JoinMethod::Other,
                combo: i,
                a_path: DEFAULT_INPUT,
                b_path: DEFAULT_INPUT,
                rows: c.rows,
                req_outer: c.req_outer,
                memoized: false,
                hash: false,
                rescan: c.rescan,
            },
            startup_counts,
        );
    }
    let (t, s) = rel.set_cheapest()?;
    Some((rel.paths.iter().map(|p| p.combo).collect(), t, s))
}

/// `cost_incremental_sort` over an input of `tuples` rows `width` bytes
/// wide costing `(startup, total)`, in order by a prefix of the sort keys
/// whose groups `estimate_num_groups` puts at `groups`, of which a LIMIT
/// reads `limit`: each group sorted on its own (at half as many rows again,
/// `cost_tuplesort` bounded by the LIMIT), the first one before any row
/// comes out, and a tuple's copy and comparison and two tuples a group of
/// overhead. `(startup, total)`.
pub fn cost_incremental_sort(
    input: (f64, f64),
    tuples: f64,
    groups: f64,
    width: i64,
    limit: Option<f64>,
) -> (f64, f64) {
    let tuples = tuples.max(2.0);
    let groups = groups.clamp(1.0, tuples);
    let group_tuples = tuples / groups;
    let group_input_run = (input.1 - input.0) / groups;
    // `cost_tuplesort` (no input cost): its startup, then an operator a row.
    let (group_startup, group_total) = cost_sort(0.0, 1.5 * group_tuples, width, limit);
    let group_run = group_total - group_startup;
    let startup = group_startup + input.0 + group_input_run;
    // `create_incremental_sort_path` passes no comparison cost of its own.
    let run = group_run
        + (group_run + group_startup) * (groups - 1.0)
        + group_input_run * (groups - 1.0)
        + CPU_TUPLE_COST * tuples
        + 2.0 * CPU_TUPLE_COST * groups;
    (startup, startup + run)
}

/// How the ORDER BY's plan puts its rows in order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OrderedBy {
    /// The path is in the ORDER BY's order already: no Sort.
    Presorted,
    /// An Incremental Sort over a path in its first key's order.
    Incremental,
    /// A Sort of every row.
    Sort,
}

/// The path PostgreSQL runs for an ORDER BY and a LIMIT over a join
/// relation of `rows` rows `width` bytes wide whose pathlist is `paths`,
/// the ORDER BY's first key in the order of class `class`.
/// `create_ordered_paths` puts in the ordered relation, by `add_path`:
/// with one key (`groups` `None`), each path already in that order as it
/// is; with more, each such path under an Incremental Sort (its first key
/// presorted, `groups` of it), and the cheapest-total path
/// (`cheapest_total`) under a Sort the LIMIT bounds (`cost_sort` with
/// `limit_tuples`), first when it is both. Then [`limit_choice`] over
/// those. The index in `paths` of the path it runs, and how its rows are
/// put in order.
#[allow(clippy::too_many_arguments)]
pub fn ordered_limit_choice(
    paths: &[JoinChoice],
    cheapest_total: usize,
    rows: f64,
    width: i64,
    class: usize,
    groups: Option<f64>,
    count: f64,
    offset: f64,
) -> Option<(usize, OrderedBy)> {
    let mut ordered = JoinRel::new(true);
    let mut kinds = Vec::new();
    let limit = Some(count + offset);
    for (i, p) in paths.iter().enumerate() {
        let in_order = p.class == Some(class);
        let mut add = |(startup, total): (f64, f64), how: OrderedBy| {
            kinds.push((i, how));
            add_path(
                &mut ordered.paths,
                JoinPath {
                    startup,
                    total,
                    keyed: true,
                    class,
                    method: p.method,
                    combo: kinds.len() - 1,
                    a_path: DEFAULT_INPUT,
                    b_path: DEFAULT_INPUT,
                    rows,
                    req_outer: 0,
                    memoized: false,
                    hash: p.hash,
                    rescan: (startup, total),
                },
                true,
            );
        };
        match groups {
            None if in_order => add((p.startup, p.total), OrderedBy::Presorted),
            _ => {
                if i == cheapest_total {
                    add(cost_sort(p.total, rows, width, limit), OrderedBy::Sort);
                }
                if let Some(groups) = groups.filter(|_| in_order) {
                    let cost =
                        cost_incremental_sort((p.startup, p.total), rows, groups, width, limit);
                    add(cost, OrderedBy::Incremental);
                }
            }
        }
    }
    let list = ordered.pathlist();
    let pick = list.get(limit_choice(&list, rows, count, offset)?)?.combo;
    kinds.get(pick).copied()
}

/// The path PostgreSQL runs under a LIMIT of `count` rows after `offset`
/// over a relation estimated at `rows`, whose pathlist is `paths`: each
/// under a Limit (`create_limit_path`, whose `adjust_limit_rows_costs`
/// charges the share of its run the rows it reads take), put in the final
/// relation by `add_path` (startup costs counting, `tuple_fraction` being
/// positive), and that relation's cheapest-total path
/// (`get_cheapest_fractional_path` with no cursor fraction). The index in
/// `paths` of the one it picks.
pub fn limit_choice(paths: &[JoinChoice], rows: f64, count: f64, offset: f64) -> Option<usize> {
    let mut finals = JoinRel::new(true);
    for (i, p) in paths.iter().enumerate() {
        let (startup, total, count_rows) =
            limit_adjusted((p.startup, p.total), rows, count, offset);
        add_path(
            &mut finals.paths,
            JoinPath {
                startup,
                total,
                keyed: p.class.is_some(),
                class: p.class.unwrap_or(USELESS_KEYS),
                method: p.method,
                combo: i,
                a_path: DEFAULT_INPUT,
                b_path: DEFAULT_INPUT,
                rows: count_rows.max(1.0),
                req_outer: 0,
                memoized: false,
                hash: p.hash,
                rescan: (startup, total),
            },
            true,
        );
    }
    let (t, _) = finals.set_cheapest()?;
    Some(finals.paths[t].combo)
}

/// A Limit of `count` rows after `offset` over a path costing `(startup,
/// total)` of a relation estimated at `rows` (`adjust_limit_rows_costs`):
/// its startup, its total and the rows it returns.
pub fn limit_adjusted(path: (f64, f64), rows: f64, count: f64, offset: f64) -> (f64, f64, f64) {
    let (mut startup, mut total) = path;
    let mut left = rows;
    if offset > 0.0 {
        let offset_rows = offset.min(rows);
        if rows > 0.0 {
            startup += (path.1 - path.0) * offset_rows / rows;
        }
        left = (left - offset_rows).max(1.0);
    }
    let count_rows = count.min(left);
    if rows > 0.0 {
        total = startup + (path.1 - path.0) * count_rows / rows;
    }
    (startup, total, count_rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `eqjoinsel`'s bound of a semi join by its inner join (RP-411).
    #[test]
    fn a_semi_selectivity_is_bounded_by_the_inner_join() {
        // An expression key (200 distinct, default) against 1000 distinct
        // over 100 inner rows: half, bounded to 100 * 1/1000.
        assert!((clamp_semi_selec(0.5, 1.0 / 1000.0, 100.0) - 0.1).abs() < 1e-12);
        assert_eq!(clamp_semi_selec(0.5, 1.0 / 1000.0, 1000.0), 0.5);
    }

    /// `eqjoinsel_semi` with both MCV lists: the matched outer MCVs, and of
    /// the rest `nd2 / nd1` of the distinct values left (RP-411).
    #[test]
    fn eqjoinsel_semi_with_mcv_lists() {
        let (a, b) = (b"a".to_vec(), b"b".to_vec());
        let m1 = [(a.clone(), 0.5f32), (b, 0.25f32)];
        let m2 = [(a, 0.5f32)];
        let k = |ndistinct: f64, mcv| KeyStats {
            ndistinct,
            default_ndistinct: false,
            null_frac: 0.0,
            mcv,
        };
        let (k1, k2) = (k(4.0, &m1[..]), k(3.0, &m2[..]));
        // nd1 3 and nd2 2 after the one match: 0.5 + 2/3 of 0.5.
        assert!((eqjoinsel_semi(&k1, &k2, 30.0) - (0.5 + 0.5 * 2.0 / 3.0)).abs() < 1e-12);
        // One side without a list: the formula without MCVs.
        let k3 = k(3.0, &[][..]);
        assert_eq!(eqjoinsel_semi(&k1, &k3, 30.0), 0.75);
    }

    /// A default inner distinct count clamped to the inner rows is no
    /// longer the default (`eqjoinsel_semi`, RP-411): `a in (select a + 0
    /// from k where b = 'v3')` matches nd2 / nd1 of the outer rows, 100 of
    /// 1,000, not half of them.
    #[test]
    fn a_clamped_default_inner_distinct_count_is_not_the_default() {
        let k = |ndistinct: f64, default_ndistinct| KeyStats {
            ndistinct,
            default_ndistinct,
            null_frac: 0.0,
            mcv: &[],
        };
        assert_eq!(
            eqjoinsel_semi(&k(1000.0, false), &k(200.0, true), 100.0),
            0.1
        );
        // Not clamped: half, as either count is the default.
        assert_eq!(
            eqjoinsel_semi(&k(1000.0, false), &k(200.0, true), 1000.0),
            0.5
        );
        // The outer side's default is never cleared.
        assert_eq!(eqjoinsel_semi(&k(200.0, true), &k(200.0, true), 100.0), 0.5);
    }

    #[test]
    fn an_anti_join_matches_every_outer_row_of_a_unique_key() {
        // `eqjoinsel_semi` of two unique keys with no MCV lists: every
        // non-NULL outer row has a match (RP-908).
        let k = KeyStats {
            ndistinct: 1000.0,
            default_ndistinct: false,
            null_frac: 0.0,
            mcv: &[],
        };
        assert_eq!(eqjoinsel_semi_no_mcv(&k, &k, 1000.0), Some(1.0));
        let half = KeyStats {
            ndistinct: 500.0,
            ..k
        };
        assert_eq!(eqjoinsel_semi_no_mcv(&k, &half, 1000.0), Some(0.5));
        let mcv = [(vec![1u8], 0.5f32)];
        let with_mcv = KeyStats { mcv: &mcv, ..k };
        assert_eq!(eqjoinsel_semi_no_mcv(&with_mcv, &k, 1000.0), None);
    }

    /// PostgreSQL 15.19's EXPLAIN of two Incremental Sorts under a LIMIT 5
    /// over merge joins of two 3,000-row tables never analysed (RP-028):
    /// `t0 JOIN t1 ON t0.b = t1.a ORDER BY t1.a, t0.c` over a Merge Join
    /// (511.19..1430.56, 60135 rows, width 12) is 523.28..3759.65, and
    /// `m0 LEFT JOIN m1 ON m0.a = m1.b ORDER BY m0.a, m0.c` over a Merge
    /// Left Join (475.86..1273.50, 52020 rows) 486.33..3288.82; 200 groups
    /// each (`DEFAULT_NUM_DISTINCT`).
    #[test]
    fn incremental_sort_costs_as_postgres_15() {
        for (input, rows, want) in [
            ((511.19, 1430.56), 60135.0, (523.28, 3759.65)),
            ((475.86, 1273.50), 52020.0, (486.33, 3288.82)),
        ] {
            let (startup, total) = cost_incremental_sort(input, rows, 200.0, 12, Some(5.0));
            assert!((startup - want.0).abs() < 0.02, "{startup} {want:?}");
            assert!((total - want.1).abs() < 0.05, "{total} {want:?}");
        }
    }

    /// `cost_hashjoin` on two clauses (RP-374): each clause is paid per
    /// built and per probed row, and the bucket is the smaller clause's.
    /// Over two 1,000-row scans costing 15 each, joined on a ten-valued
    /// column and on one unique to the hashed side (`inner_unique`, the
    /// clauses' selectivity 0.1 x 0.001), PostgreSQL 15.19 prints
    /// `Hash Join (cost=30.00..50.25 rows=100 width=14)`.
    #[test]
    fn a_hash_join_on_two_clauses_pays_each_and_buckets_on_the_smaller() {
        let mcv: Vec<(Vec<u8>, f32)> = (0..10).map(|v| (vec![v], 0.1f32)).collect();
        let b = KeyStats {
            ndistinct: 10.0,
            default_ndistinct: false,
            null_frac: 0.0,
            mcv: &mcv,
        };
        let a = KeyStats {
            ndistinct: 1000.0,
            default_ndistinct: false,
            null_frac: 0.0,
            mcv: &[],
        };
        let side = |unique: bool| JoinSide {
            rows: 1000.0,
            tuples: 1000.0,
            scan: (0.0, 15.0),
            startup_scan: (0.0, 15.0),
            ordered: None,
            scan_ordered: false,
            unique,
            ndistinct: 10.0,
            default_ndistinct: false,
            key_ops: 0.0,
            rel_rows: 1000.0,
            width: Some(7),
            extra: ExtraKeys {
                n: 1,
                ..ExtraKeys::default()
            },
            null_frac: 0.0,
            mcv_freq: 0.0,
            markable: true,
        };
        let (startup, total) = hash_join_stats(&side(false), &side(true), 0.1 * 0.001, &[b, a]);
        assert!((startup - 30.0).abs() < 1e-9, "{startup}");
        assert!((total - 50.25).abs() < 1e-9, "{total}");
    }

    /// A join relation built from two pairs (RP-354): a parameterized
    /// inner belongs to its own pair only. Without one the cheaper pair
    /// wins as [`cheapest_nest_loop_of`] picks it; with a cheap index scan
    /// as the second pair's inner, parameterized by its outer and cached
    /// under a Memoize over a thousand calls of ten values, the second
    /// pair's memoized loop is kept.
    #[test]
    fn a_pairs_parameterized_inner_is_its_own() {
        let small = (0.0, 15.0, 1000.0, 7);
        let lower = (0.0, 15032.5, 333_333.0, 14);
        let pairs: Vec<NestLoopPair> = vec![(small, small, 0.0025), (lower, small, 0.0025)];
        let none = vec![[None, None]; 2];
        assert_eq!(
            cheapest_nest_loop_of_param(&pairs, &none),
            cheapest_nest_loop_of(&pairs)
        );
        let inner = ParamInner {
            startup: 0.28,
            total: 6.14,
            rows: 333.0,
            qual: 0.0,
            memo: Some(MemoKey::column(10.0, false, 1000.0, 1000.0)),
        };
        let (pick, plan) =
            cheapest_nest_loop_of_param(&pairs, &[[None, None], [Some(inner), None]]).unwrap();
        assert_eq!(pick, 0, "the first pair is still the cheaper");
        assert!(!plan.param);
        let only = &pairs[1..];
        let (pick, plan) = cheapest_nest_loop_of_param(only, &[[Some(inner), None]]).unwrap();
        assert_eq!(pick, 0);
        assert!(
            plan.param && !plan.b_outer && plan.memoize.is_some(),
            "{plan:?}"
        );
        assert!(cheapest_nest_loop_of_param(only, &none).is_none());
    }

    /// `mergejoinscansel` (RP-366): over two integer columns whose values
    /// are all most common values, the left `1..=10` and the right
    /// `6..=15`, the left is skipped up to the right's least value and the
    /// right is read only up to the left's greatest.
    #[test]
    fn mergejoinscansel_bounds_each_side_by_the_other() {
        use crate::colstats::{int_key, Column, Slots};
        use crate::hashagg::ColumnStats;
        let slots = |lo: i64| Slots {
            mcv: (lo..lo + 10).map(|v| (int_key(v), 0.1f32)).collect(),
            histogram: Vec::new(),
            correlation: None,
            mcv_complete: true,
            sorted: false,
        };
        let stats = ColumnStats {
            null_frac: 0.0,
            distinct: 10.0,
            width: 4,
        };
        let (sl, sr) = (slots(1), slots(6));
        let col = |s| Column {
            stats: Some((stats, s)),
            unique: false,
            boolean: false,
            numeric: true,
            scalar: None,
            ordered: false,
            string: false,
            c_collation: false,
            foreign_collation: false,
            collation: None,
            actual: None,
            pad: 0,
            tuples: 1000.0,
        };
        let (ls, le, rs, re) = mergejoinscansel(&col(&sl), &col(&sr)).expect("integers");
        // Left values below 6: 1..=5, half. Right values up to 10: 6..=10,
        // half. The other start and end stay 0 and 1.
        assert!((ls - 0.5).abs() < 1e-6, "{ls}");
        assert_eq!(le, 1.0);
        assert_eq!(rs, 0.0);
        assert!((re - 0.5).abs() < 1e-6, "{re}");
    }

    /// `eqjoinsel_inner` (RP-330): two complete MCV lists of the same ten
    /// values join at their frequency products, 10 x 0.1 x 0.1; a NULL
    /// fraction and an unmatched remainder spread over the values left;
    /// without MCVs, `(1 - nf1)(1 - nf2) / max(nd)`.
    #[test]
    fn eqjoinsel_inner_matches_selfuncs() {
        let ten: Vec<(Vec<u8>, f32)> = (0..10u8).map(|v| (vec![v], 0.1f32)).collect();
        let k = KeyStats {
            ndistinct: 10.0,
            default_ndistinct: false,
            null_frac: 0.0,
            mcv: &ten,
        };
        assert!((eqjoinsel_inner(&k, &k) - 0.1).abs() < 1e-7);
        let two: Vec<(Vec<u8>, f32)> = vec![(vec![0], 0.25), (vec![99], 0.25)];
        let k2 = KeyStats {
            ndistinct: 20.0,
            default_ndistinct: false,
            null_frac: 0.2,
            mcv: &two,
        };
        // matched 0.25 x 0.1; k's 0.9 unmatched over k2's 18 others
        // (0.3 left of it) and k2's 0.25 unmatched over k's 9 others.
        let one = 0.025 + 0.9 * 0.3 / 18.0 + 0.0;
        let other = 0.025 + 0.25 * 0.0 / 8.0 + 0.3 * (0.0 + 0.9) / 9.0;
        let got = eqjoinsel_inner(&k, &k2);
        assert!((got - f64::min(one, other)).abs() < 1e-7, "{got}");
        let none = KeyStats { mcv: &[], ..k2 };
        assert!((eqjoinsel_inner(&k, &none) - 0.8 / 20.0).abs() < 1e-12);
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.006
    }

    /// PostgreSQL 15.19, fresh tables of 20 rows: jp (a int primary key, b
    /// int) and jq (a int primary key, c int), 10 pages of 226 rows each;
    /// jn and jm the same without a key.
    fn pk() -> JoinSide {
        JoinSide {
            rows: 2260.0,
            tuples: 2260.0,
            scan: (0.0, 32.60),
            startup_scan: (0.0, 32.60),
            ordered: Some((0.155, 82.055)),
            scan_ordered: false,
            unique: true,
            ndistinct: 2260.0,
            default_ndistinct: false,
            key_ops: 0.0,
            rel_rows: 2260.0,
            width: None,
            extra: ExtraKeys::default(),
            null_frac: 0.0,
            mcv_freq: 0.0,
            markable: true,
        }
    }
    fn plain() -> JoinSide {
        JoinSide {
            ordered: None,
            unique: false,
            ndistinct: 200.0,
            default_ndistinct: true,
            ..pk()
        }
    }

    /// A Merge Anti Join (RP-1389): PostgreSQL 15.20, `e` (1,000 rows,
    /// width 7, its Seq Scan 0.00..15.00) anti joined to itself on `e.a =
    /// e2.a + 1 + 1`, both sorted (64.83..67.33): `Merge Anti Join
    /// (cost=129.66..159.66)`. Every clause a merge clause, so
    /// `skip_mark_restore`: nothing rescanned however many rows match,
    /// and no Material.
    #[test]
    fn a_merge_anti_join_skips_mark_and_restore() {
        let e = JoinSide {
            rows: 1000.0,
            tuples: 1000.0,
            scan: (0.0, 15.0),
            startup_scan: (0.0, 15.0),
            rel_rows: 1000.0,
            width: Some(7),
            key_ops: 0.0,
            ..plain()
        };
        let e2 = JoinSide { key_ops: 2.0, ..e };
        let m = merge_anti_join_sorted(&e, &e2, (0.0, 1.0), 1000.0);
        assert_eq!(
            (format!("{:.2}", m.startup), format!("{:.2}", m.total)),
            ("129.66".to_string(), "159.66".to_string())
        );
        assert_eq!(m.material, None);
        // Five matches an outer row would rescan the inner's Sort in an
        // inner join; an anti join stops at the first.
        let many = merge_anti_join_sorted(&e, &e2, (0.0, 1.0), 5000.0);
        assert_eq!(many.material, None);
        assert!((many.total - m.total - 4000.0 * CPU_TUPLE_COST).abs() < 1e-9);
    }

    /// `initial_cost_mergejoin`'s scan fractions (RP-401): PostgreSQL
    /// 15.19, `s` (30 rows, keys 1..30, width 20) joined to `k` (1,000
    /// rows, a primary key 1..1000, its index scan 0.28..43.27, width 7):
    /// the merge reads `k`'s index only to `k.a = 30` and costs
    /// 2.31..4.13; read whole it would cost 43.27 and more.
    #[test]
    fn a_merge_stops_reading_its_index_at_the_other_sides_largest_key() {
        let k = JoinSide {
            rows: 1000.0,
            tuples: 1000.0,
            scan: (0.0, 15.0),
            startup_scan: (0.0, 15.0),
            ordered: Some((0.275, 43.275)),
            scan_ordered: false,
            unique: true,
            ndistinct: 1000.0,
            default_ndistinct: false,
            key_ops: 0.0,
            rel_rows: 1000.0,
            width: Some(7),
            extra: ExtraKeys::default(),
            null_frac: 0.0,
            mcv_freq: 0.0,
            markable: true,
        };
        let s = JoinSide {
            rows: 30.0,
            tuples: 30.0,
            scan: (0.0, 1.30),
            startup_scan: (0.0, 1.30),
            ordered: None,
            unique: false,
            ndistinct: 30.0,
            rel_rows: 30.0,
            width: Some(20),
            ..k
        };
        let m = merge_join_plan(&k, &s, (true, false), (0.0, 0.03, 0.0, 1.0), 0.0, true)
            .expect("a plan");
        assert_eq!(format!("{:.2}..{:.2}", m.startup, m.total), "2.31..4.13");
        assert_eq!(m.presorted, (true, false));
        assert_eq!(
            format!("{:.2}..{:.2}", m.inner_sort.0, m.inner_sort.1),
            "2.04..2.11"
        );
        let whole = merge_join_plan(&k, &s, (true, false), WHOLE, 0.0, true).expect("a plan");
        assert!(whole.total > 43.0, "{}", whole.total);
    }

    /// The join order search's merge (`JoinRel::add_paths`) reads its
    /// inputs' `mergejoinscansel` fractions as `merge_join_plan` does
    /// (RP-1059): the measured case above, `k`'s index read only to
    /// `k.a = 30`, costs the same 2.31..4.13; read whole it is the plain
    /// merge's cost.
    #[test]
    fn the_searchs_merge_reads_its_scan_fractions() {
        let k = JoinSide {
            rows: 1000.0,
            tuples: 1000.0,
            scan: (0.0, 15.0),
            startup_scan: (0.0, 15.0),
            ordered: Some((0.275, 43.275)),
            scan_ordered: false,
            unique: true,
            ndistinct: 1000.0,
            default_ndistinct: false,
            key_ops: 0.0,
            rel_rows: 1000.0,
            width: Some(7),
            extra: ExtraKeys::default(),
            null_frac: 0.0,
            mcv_freq: 0.0,
            markable: true,
        };
        let s = JoinSide {
            rows: 30.0,
            tuples: 30.0,
            scan: (0.0, 1.30),
            startup_scan: (0.0, 1.30),
            ordered: None,
            unique: false,
            ndistinct: 30.0,
            rel_rows: 30.0,
            width: Some(20),
            ..k
        };
        let sel = join_selectivity(&k, &s);
        let (st, tt) = merge_join_scansel(&k, &s, (true, false), 0.0, sel, (0.0, 0.03, 0.0, 1.0))
            .expect("a cost");
        assert_eq!(format!("{st:.2}..{tt:.2}"), "2.31..4.13");
        let mut rel = JoinRel::new(false);
        rel.set_merge_scansel((0.0, 0.03, 0.0, 1.0));
        rel.add_paths(0, &k, &s, false, true);
        let best = rel.cheapest(None, 30.0).expect("a path");
        assert_eq!(
            format!("{:.2}..{:.2}", best.startup, best.total),
            "2.31..4.13"
        );
        // Its Sort of `s` is read once: no Materialize (RP-1059).
        assert_eq!(rel.merge_materializes(&best, &k, &s, false), Some(false));
        assert_eq!(
            merge_join_scansel(&k, &s, (true, false), 0.0, sel, WHOLE),
            merge_join(&k, &s, true, false)
        );
        // An inner read through its index and rescanned for each outer
        // duplicate is cheaper materialised (`final_cost_mergejoin`).
        let dup = JoinSide {
            unique: false,
            ndistinct: 10.0,
            ..k
        };
        let outer = JoinSide {
            ordered: None,
            ..dup
        };
        let sel = join_selectivity(&outer, &dup);
        let (_, _, material) =
            merge_join_scansel_material(&outer, &dup, (false, true), 0.0, sel, WHOLE)
                .expect("a cost");
        assert!(material);
        // One read once is not, unless it supports no mark and restore: a
        // join's output read in its own order (RP-1059).
        let once = JoinSide {
            ndistinct: 1000.0,
            ..dup
        };
        let (one, few) = (
            JoinSide { rows: 1.0, ..outer },
            JoinSide {
                markable: false,
                ..once
            },
        );
        let read = |inner: &JoinSide, by_index: bool| {
            let sel = join_selectivity(&one, inner);
            merge_join_scansel_material(&one, inner, (false, by_index), 0.0, sel, WHOLE)
                .expect("a cost")
        };
        assert!(!read(&once, true).2);
        assert!(read(&few, true).2);
        assert!(read(&few, true).1 > read(&once, true).1);
        // Sorted, it is its Sort that is rescanned.
        assert!(!read(&few, false).2);
    }

    /// A hashed side's measured key carried on its `JoinSide` (RP-1059)
    /// prices a hash join as its `KeyStats` do: the null fraction in the
    /// clause's selectivity (`eqjoinsel_inner` with no MCV list on the
    /// other side), the most common value scaling the bucket.
    #[test]
    fn a_measured_key_on_the_side_prices_as_its_statistics() {
        let mcv = [(vec![1u8], 0.05f32)];
        let inner = JoinSide {
            rows: 1000.0,
            tuples: 1000.0,
            scan: (0.0, 15.0),
            startup_scan: (0.0, 15.0),
            ordered: None,
            scan_ordered: false,
            unique: false,
            ndistinct: 50.0,
            default_ndistinct: false,
            key_ops: 0.0,
            rel_rows: 1000.0,
            width: Some(7),
            extra: ExtraKeys::default(),
            null_frac: 0.2,
            // As `pg_statistic` stores it, a float4.
            mcv_freq: f64::from(0.05f32),
            markable: true,
        };
        let outer = JoinSide {
            ndistinct: 1000.0,
            null_frac: 0.0,
            mcv_freq: 0.0,
            markable: true,
            unique: true,
            ..inner
        };
        let ki = KeyStats {
            ndistinct: 50.0,
            default_ndistinct: false,
            null_frac: 0.2,
            mcv: &mcv,
        };
        let ko = KeyStats {
            ndistinct: 1000.0,
            default_ndistinct: false,
            null_frac: 0.0,
            mcv: &[],
        };
        let sel = eqjoinsel_inner(&ko, &ki);
        assert_eq!(
            join_rows(&outer, &inner, false),
            clamp_row_est(1000.0 * 1000.0 * sel)
        );
        assert_eq!(
            hash_join(&outer, &inner),
            hash_join_stats(&outer, &inner, sel, &[ki])
        );
        // Without its MCV the bucket is the plain `1 / nd`, cheaper.
        let flat = JoinSide {
            mcv_freq: 0.0,
            markable: true,
            ..inner
        };
        assert!(hash_join(&outer, &flat).1 < hash_join(&outer, &inner).1);
    }

    /// A Parallel Hash Join (RP-1706): PostgreSQL 15.20, `w` (20,000 rows of
    /// width 908, 2,500 pages) and `big` (20,000 of width 608, 1,667 pages),
    /// both analysed and unique-valued, one worker: each Parallel Seq Scan
    /// returns 11,765 rows a participant (`w` 0.00..2617.65, `big`
    /// 0.00..1784.65), and the hash of `big` that takes two batches alone
    /// (`Hash Join (cost=3660.00..12750.00)`) fits one in the two
    /// participants' combined `hash_mem`: `Parallel Hash Join
    /// (cost=1931.71..4662.69 rows=11765)`.
    #[test]
    fn a_parallel_hash_sizes_its_table_in_combined_hash_mem() {
        assert_eq!(hash_table_size(20_000.0, 608).1, 2);
        assert_eq!(hash_table_size_with(20_000.5, 608, Some(1)), (32_768, 1));
        let side = |pages: f64, width: i64| JoinSide {
            rows: 11_765.0,
            tuples: 20_000.0,
            rel_rows: 20_000.0,
            scan: (0.0, pages + 200.0 / 1.7),
            startup_scan: (0.0, pages + 200.0 / 1.7),
            width: Some(width),
            ndistinct: 20_000.0,
            default_ndistinct: false,
            ..plain()
        };
        let (w, big) = (side(2500.0, 908), side(1667.0, 608));
        let (startup, total) =
            hash_join_partial(&w, &big, 1.0 / 20_000.0, &[], Some((11_765.0 * 1.7, 1)));
        assert_eq!(format!("{startup:.2}..{total:.2}"), "1931.71..4662.69");
    }

    #[test]
    fn a_hash_table_past_work_mem_is_split_into_batches() {
        // PostgreSQL 15.19, five 20-row tables never analysed (2,040 rows
        // estimated each), t1.a a primary key: the top Hash Join of
        // `t0 join t1 on t0.b = t1.c join t2 on t2.a = t1.a join t3 on
        // t2.a = t3.a join t4 on t3.b = t4.c` hashes t0-t1-t3-t4 (212,242
        // rows, width 16, 1152.59..3909.45) under a Seq Scan of t2 (width
        // 4): Hash Join (7599.47..11075.59), two batches.
        assert_eq!(hash_table_size(212_242.0, 16), (262_144, 2));
        assert_eq!(hash_table_size(20_808.0, 8).1, 1);
        let t2 = JoinSide {
            rows: 2040.0,
            tuples: 2040.0,
            rel_rows: 2040.0,
            scan: (0.0, 30.40),
            startup_scan: (0.0, 30.40),
            width: Some(4),
            ..plain()
        };
        let hashed = JoinSide {
            rows: 212_242.0,
            tuples: 2040.0,
            rel_rows: 2040.0,
            scan: (1152.59, 3909.45),
            startup_scan: (1152.59, 3909.45),
            ndistinct: 2040.0,
            default_ndistinct: false,
            width: Some(16),
            ..plain()
        };
        let (s, t) = hash_join(&t2, &hashed);
        assert!(close(s, 7599.47) && close(t, 11075.59), "{s} {t}");
        // Rotated right by log2(nbuckets), masked by nbatch - 1.
        assert_eq!(hash_batch(1 << 18, 262_144, 2), 1);
        assert_eq!(hash_batch((1 << 18) - 1, 262_144, 2), 0);
        assert_eq!(hash_batch(u32::MAX, 1024, 1), 0);
    }

    #[test]
    fn a_left_nest_loop_keeps_its_outer_side() {
        // PostgreSQL 15.19, `zs left join e on e.a < zs.a`: e outer would be
        // cheaper (166.12), but a LEFT join's nested loop keeps zs outer,
        // e materialised (0.00..20.00), the join 0.00..168.60 (RP-354).
        let e = (0.0, 15.0, 1000.0, 7);
        let zs = (0.0, 1.10, 10.0, 6);
        let p = cheapest_nest_loop_left(zs, e, CPU_OPERATOR_COST);
        assert!(!p.b_outer && p.materialized, "{p:?}");
        assert!(close(p.total, 168.60), "{p:?}");
        assert_eq!(p.material, Some((0.0, 20.0)));
    }

    #[test]
    fn a_cross_nest_loop_is_priced_and_ordered_as_postgres_does() {
        // PostgreSQL 15.19, two analysed 1,000-row tables (width 7) joined
        // by one `<`: a Nested Loop (0.00..15032.50) over a Material of the
        // second (0.00..20.00); with equal costs the first order stays.
        let e = (0.0, 15.0, 1000.0, 7);
        let p = cheapest_nest_loop(e, e, CPU_OPERATOR_COST);
        assert!(!p.b_outer && p.materialized, "{p:?}");
        assert!(close(p.total, 15032.50), "{p:?}");
        assert_eq!(p.material, Some((0.0, 20.0)));
        // `FROM zs, e` (zs 10 rows, width 6): e is the cheaper outer
        // side, zs materialised (0.00..1.15), the join 0.00..166.12.
        let zs = (0.0, 1.10, 10.0, 6);
        let p = cheapest_nest_loop(zs, e, CPU_OPERATOR_COST);
        assert!(p.b_outer && p.materialized, "{p:?}");
        assert!(close(p.total, 166.12), "{p:?}");
        assert!(close(p.material.unwrap().1, 1.15), "{p:?}");
        // One outer row: rescanning the inner costs nothing more, so the
        // plain scan is cheaper than materialising it.
        let one = (0.0, 1.01, 1.0, 4);
        let p = cheapest_nest_loop(one, e, 0.0);
        assert!(
            !p.b_outer && !p.materialized && p.material.is_none(),
            "{p:?}"
        );
    }

    #[test]
    fn an_inner_unique_side_stops_a_nest_loop_at_its_match() {
        // RP-369's join: e (1,000 rows) and k cut to one row by its
        // primary key. The cheapest loop has k outer, reading e once:
        // 0.28 + 8.01 + 15.00 + 1,000 pairs x (0.01 + 0.0025) = 35.79,
        // above the 27.04 Hash Join PostgreSQL 15.19 keeps.
        let e = (0.0, 15.0, 1000.0, 7);
        let k = (0.28, 8.29, 1.0, 7);
        let plain = cheapest_nest_loop(e, k, CPU_OPERATOR_COST);
        assert!(plain.b_outer && close(plain.total, 35.79), "{plain:?}");
        // k `inner_unique` (each outer row stops at its first match) can
        // only make the e-outer loops cheaper, never the plan dearer.
        let semi = cheapest_nest_loop_semi(e, k, CPU_OPERATOR_COST, [None, Some((0.1, 1.0))]);
        assert!(semi.total <= plain.total, "{semi:?} {plain:?}");
        // With one row inner and many outer, the semi-join factors cut
        // the pairs read: 1,000 outer rows over a 50-row inner side.
        let wide = (0.0, 1.5, 50.0, 7);
        let base = cheapest_nest_loop_semi(e, wide, CPU_OPERATOR_COST, [None, None]);
        let uniq = cheapest_nest_loop_semi(e, wide, CPU_OPERATOR_COST, [None, Some((0.1, 50.0))]);
        assert!(uniq.total < base.total, "{uniq:?} {base:?}");
    }

    #[test]
    fn joins_cost_as_postgres_does() {
        // jp join jq on a: Hash Join (60.85..99.39).
        let (s, t) = hash_join(&pk(), &pk());
        assert!(close(s, 60.85) && close(t, 99.39), "{s} {t}");
        // Merge Join over both index scans (0.31..198.01).
        let (s, t) = merge_join(&pk(), &pk(), true, true).unwrap();
        assert!(close(s, 0.31) && close(t, 198.01), "{s} {t}");
        // jn join jm on a: Merge Join over two Sorts (317.01..711.38).
        let (s, t) = merge_join(&plain(), &plain(), false, false).unwrap();
        assert!(close(s, 317.01) && close(t, 711.38), "{s} {t}");
        assert_eq!(join_rows(&plain(), &plain(), false), 25538.0);
        // jp join jq on jp.b = jq.c + 3: the clause evaluates `+` too, so
        // the Merge Join over two Sorts costs 317.01..780.88.
        let expr = JoinSide {
            key_ops: 1.0,
            ..plain()
        };
        let (s, t) = merge_join(&plain(), &expr, false, false).unwrap();
        assert!(close(s, 317.01) && close(t, 780.88), "{s} {t}");
    }

    #[test]
    fn the_method_postgres_picks_for_a_whole_join() {
        // Two keys: a Hash Join, jp probing (60.85..99.39), one match a row.
        assert_eq!(cheapest_join(&pk(), &pk(), false, None), JoinMethod::Other);
        // Two plain columns, many to many: a Merge Join over two Sorts.
        assert_eq!(
            cheapest_join(&plain(), &plain(), false, None),
            JoinMethod::MergeOuterA {
                a_by_index: false,
                b_by_index: false
            }
        );
    }

    #[test]
    fn nested_loops_cost_as_postgres_does() {
        // jp join jq on b = c, under a LIMIT: a Nested Loop over a
        // Materialize of jq (0.00..76684.85).
        let (s, t) = nest_loop(&plain(), &plain(), true);
        assert!(close(s, 0.0) && close(t, 76684.85), "{s} {t}");
    }

    #[test]
    fn a_join_of_three_relations_keeps_its_cheapest_pair() {
        // `e join e e2 on e.a < e2.a join e e3 on e2.a < e3.a`, 1,000
        // analysed rows each (PostgreSQL 15.19): {e, e2} is a Nested Loop
        // over a Materialize of e2 (0.00..15032.50, 333,333 rows), and the
        // three a Nested Loop of that over a Materialize of e3
        // (0.00..5015045.00). {e2, e3} with e costs the same, so the
        // earlier pair is kept.
        let scan = (0.0, 15.0, 1000.0, 7);
        let lower = cheapest_nest_loop(scan, scan, CPU_OPERATOR_COST);
        assert!(close(lower.total, 15032.50), "{lower:?}");
        assert!(!lower.b_outer && lower.material == Some((0.0, 20.0)));
        let pair = (
            (lower.startup, lower.total, 333_333.0, 14),
            scan,
            CPU_OPERATOR_COST,
        );
        let (pick, top) = cheapest_nest_loop_of(&[pair, pair]).expect("two pairs");
        assert_eq!(pick, 0);
        assert!(close(top.total, 5_015_045.0) && !top.b_outer, "{top:?}");
        assert_eq!(top.material, Some((0.0, 20.0)));
        // A dearer first pair loses to the second.
        let dear = ((0.0, 30_000.0, 333_333.0, 14), scan, CPU_OPERATOR_COST);
        assert_eq!(cheapest_nest_loop_of(&[dear, pair]).map(|p| p.0), Some(1));
        assert!(cheapest_nest_loop_of(&[]).is_none());
    }

    #[test]
    fn the_method_postgres_picks_under_a_where_or_a_limit() {
        // `where jp.a >= 2 and jq.c < 4`: a bitmap heap scan of jp
        // (9.99..29.40) and a seq scan of jq (0.00..38.25), 753 rows each.
        // The two hash joins cost the same in total; jq outer starts sooner
        // (38.82..177.89), so `add_path` keeps it.
        let jp = JoinSide {
            rows: 753.0,
            rel_rows: 753.0,
            scan: (9.99, 29.40),
            startup_scan: (0.0, 38.25),
            ..plain()
        };
        let jq = JoinSide {
            rows: 753.0,
            rel_rows: 753.0,
            scan: (0.0, 38.25),
            startup_scan: (0.0, 38.25),
            ..plain()
        };
        // The scans' costs are as EXPLAIN rounds them, so to a cent.
        let (s, t) = hash_join(&jq, &jp);
        assert!(
            (s - 38.82).abs() < 0.01 && (t - 177.89).abs() < 0.01,
            "{s} {t}"
        );
        assert_eq!(cheapest_join(&jp, &jq, false, None), JoinMethod::HashOuterB);
        // `limit 5` over the whole join: the nested loop, jp outer.
        assert_eq!(
            cheapest_join(&plain(), &plain(), false, Some(5.0)),
            JoinMethod::Other
        );
        // `limit 3000`: the hash join again (60.85..992.93).
        assert_eq!(
            cheapest_join(&plain(), &plain(), false, Some(3000.0)),
            JoinMethod::HashOuterA
        );
    }

    #[test]
    fn the_plans_postgres_picks_for_an_equivalence_class_with_a_constant() {
        // `where jp.b = 2`: both sides filtered to 11 rows (38.25).
        let side = JoinSide {
            rows: 11.0,
            rel_rows: 11.0,
            scan: (0.0, 38.25),
            startup_scan: (0.0, 38.25),
            ..plain()
        };
        // An inner join has no join clause left: a Nested Loop over a
        // Materialize (0.00..78.04).
        let (s, t) = nest_loop_with(&side, &side, true, 0.0);
        assert!(close(s, 0.0) && close(t, 78.04), "{s} {t}");
        assert_eq!(cheapest_cross_join(&side, &side, None), JoinMethod::Other);
        // A LEFT join keeps the ON, selecting every pair: the Hash Left
        // Join (38.39..77.89) is fuzzily as cheap as the Nested Loop Left
        // Join (0.00..78.34), which starts sooner.
        let (s, t) = nest_loop(&side, &side, true);
        assert!(close(s, 0.0) && close(t, 78.34), "{s} {t}");
        assert_eq!(
            cheapest_implied_join(&side, &side, true, None),
            JoinMethod::Other
        );
    }

    #[test]
    fn a_join_of_a_join_costs_as_postgres_does() {
        // jp join jq on b = c join jn on jq.a = jn.a: jq and jn first, a
        // Hash Join (60.85..99.39, 2,260 rows), then a Merge Join of its
        // output sorted by jq.c with jp sorted by b (383.81..778.18).
        let mut rel = JoinRel::new(false);
        rel.add_paths(0, &plain(), &pk(), false, true);
        let first = rel.cheapest(None, 2260.0).unwrap();
        assert!(
            close(first.startup, 60.85) && close(first.total, 99.39),
            "{first:?}"
        );
        let joined = JoinSide {
            scan: (first.startup, first.total),
            startup_scan: (first.startup, first.total),
            ordered: None,
            ..plain()
        };
        let (s, t) = merge_join(&joined, &plain(), false, false).unwrap();
        assert!(close(s, 383.81) && close(t, 778.18), "{s} {t}");
    }

    #[test]
    fn a_merge_join_reads_a_pair_merged_on_its_key_unsorted() {
        // jp join jq on b = c join jn on jp.b = jn.d: one equivalence class.
        // jp-jq merge (317.01..711.38, 25,538 rows, in key order), then a
        // Merge Join with jn sorted outer and that pair, materialised,
        // inner (475.52..5209.87).
        let mut rel = JoinRel::new(false);
        rel.add_paths(0, &plain(), &plain(), false, true);
        let pair = rel.cheapest(None, 25538.0).unwrap();
        assert_eq!(Some(pair), rel.cheapest_keyed());
        let joined = JoinSide {
            rows: 25538.0,
            scan: (pair.startup, pair.total),
            startup_scan: (pair.startup, pair.total),
            ordered: Some((pair.startup, pair.total)),
            scan_ordered: true,
            ..plain()
        };
        let mut top = JoinRel::new(false);
        top.add_paths(0, &joined, &plain(), false, true);
        let best = top.cheapest(None, 288579.0).unwrap();
        assert!(
            close(best.startup, 475.52) && close(best.total, 5209.87),
            "{best:?}"
        );
        assert_eq!(
            best.method,
            JoinMethod::MergeOuterB {
                a_by_index: true,
                b_by_index: false
            }
        );
    }

    #[test]
    fn a_backward_scans_order_is_its_own_pathkey_list() {
        // Under a DESC NULLS LAST ORDER BY the backward scan's DESC NULLS
        // FIRST is neither the class's own order nor the forward scan's.
        let c = 1 << 20;
        assert_ne!(back_keys(c), asc_keys(c));
        assert_ne!(back_keys(c), c);
        assert_eq!(back_keys(c) & !BACK_KEYS, c);
    }

    #[test]
    fn an_order_nothing_above_uses_is_no_order() {
        // `truncate_useless_pathkeys`: the same merge join, its order kept
        // for a clause still to come and dropped when none is.
        let mut kept = JoinRel::new(false);
        kept.add_paths_on(0, 1, &plain(), &plain(), false, true);
        assert!(kept.cheapest_keyed_on(1).is_some());
        let mut dropped = JoinRel::new(false);
        dropped.add_paths_on(0, USELESS_KEYS, &plain(), &plain(), false, true);
        assert!(dropped.paths.iter().all(|p| !p.keyed));
        assert_eq!(
            dropped.cheapest(None, 20808.0).map(|c| c.total),
            kept.cheapest(None, 20808.0).map(|c| c.total)
        );
    }

    /// `build_join_pathkeys` gives a right join none (RP-1059): a LEFT
    /// join's ordered paths are its merge joins with the preserved side
    /// outer, a Merge Right Join never one of them.
    #[test]
    fn the_search_weighs_a_nested_loop_over_a_probed_scan() {
        // A few outer rows probing a unique index cost less than a hash or
        // merge join of the whole inner; the path names the probe.
        let few = JoinSide {
            rows: 4.0,
            rel_rows: 4.0,
            tuples: 4.0,
            scan: (0.0, 1.04),
            startup_scan: (0.0, 1.04),
            ndistinct: 4.0,
            ..plain()
        };
        let probe = ProbePath {
            path: InPath {
                req_outer: 1,
                indexed: true,
                ..InPath::scan(0.28, 2.5, 1.0, None)
            },
            enforces: true,
        };
        let best = |probes, left| {
            let mut rel = JoinRel::new(false);
            rel.set_probes(probes);
            rel.add_paths(0, &few, &pk(), left, true);
            rel.cheapest(None, 4.0).expect("a path")
        };
        let probed = best([(vec![probe], 8), (Vec::new(), 0)], false);
        assert_eq!(probed.method, JoinMethod::Other);
        assert!(!probed.hash && !probed.memoized);
        assert_eq!((probed.a_path, probed.b_path), (DEFAULT_INPUT, 0));
        let none = best(Default::default(), false);
        assert!(none.total > probed.total);
        assert_eq!(none.b_path, DEFAULT_INPUT);
        // One another class member probes leaves the clause to check.
        let filtered = ProbePath {
            enforces: false,
            ..probe
        };
        let filtered = best([(vec![filtered], 8), (Vec::new(), 0)], false);
        assert!(filtered.total > probed.total);
        // A LEFT join's preserved side is never a nested loop's inner.
        let preserved = best([(Vec::new(), 0), (vec![probe], 8)], true);
        assert_eq!(preserved.a_path, DEFAULT_INPUT);
    }

    #[test]
    fn a_merge_right_join_is_in_no_order() {
        let mut rel = JoinRel::new(false);
        rel.add_paths(0, &pk(), &plain(), true, true);
        assert!(rel
            .paths
            .iter()
            .filter(|p| matches!(p.method, JoinMethod::MergeRightB { .. }))
            .all(|p| !p.keyed));
        assert!(matches!(
            rel.cheapest_keyed().map(|c| c.method),
            Some(JoinMethod::MergeOuterA { .. })
        ));
    }

    #[test]
    fn the_plans_postgres_picks_under_an_order_by() {
        // Two primary keys: a Merge Join in key order on top.
        assert!(ordered_join_on_top(&pk(), &pk(), false, true, 1.0));
        assert!(ordered_join_on_top(&pk(), &pk(), true, true, 1.0));
        // One side keyed: a Hash Join with a Sort on top.
        assert!(!ordered_join_on_top(&pk(), &plain(), false, true, 1.0));
        // A cursor plans for a tenth of the rows: there the merge join over
        // the key's index and a Sort of the other side starts sooner.
        assert!(ordered_join_on_top(&pk(), &plain(), false, true, 0.1));
        // Neither: a Merge Join over two Sorts.
        assert!(ordered_join_on_top(&plain(), &plain(), false, true, 1.0));
    }

    #[test]
    fn a_nested_loop_over_a_unique_parameterized_inner() {
        // PostgreSQL 15.19, three 20-row tables never analysed, lm1.a and
        // lm2.a primary keys: `lm0 join lm1 on lm0.b = lm1.a` is a Nested
        // Loop (0.15..425.16) of lm0's Seq Scan (0.00..30.40, 2,040 rows)
        // and lm1's Index Scan parameterized by lm0.b (0.15..0.19, 1 row),
        // the inner unique: each outer row's scan stops at its match.
        let outer = InPath::scan(0.0, 30.40, 2040.0, None);
        let inner = InPath {
            rows: 1.0,
            req_outer: 1,
            indexed: true,
            ..InPath::scan(0.1525, 0.193_529_4, 1.0, None)
        };
        let sel = 1.0 / 2040.0;
        let (s, t) = nestloop_cost(&outer, &inner, Some((sel, 2040.0)), true, 0.0);
        assert!(close(s, 0.15) && (t - 425.16).abs() < 0.02, "{s} {t}");
    }

    #[test]
    fn a_memoize_over_a_parameterized_inner() {
        // PostgreSQL 15.19, the same tables with plain indexes on a: a
        // Nested Loop (1.60..62.42) of a Hash Join (1.45..41.54, 204 rows)
        // and a Memoize (0.15..0.77) of lm2's Index Only Scan (0.14..0.76,
        // 1 row) keyed on lm1.b (20 values in 20 rows). The inputs are as
        // EXPLAIN rounds them.
        let outer = InPath::scan(1.45, 41.54, 204.0, None);
        let inner = InPath {
            req_outer: 2,
            indexed: true,
            ..InPath::scan(0.14, 0.76, 1.0, None)
        };
        let key = MemoKey::column(20.0, false, 20.0, 20.0);
        let m = memoize(&inner, &key, 204.0, 4);
        assert!(close(m.startup, 0.15) && close(m.total, 0.77), "{m:?}");
        let (s, t) = nestloop_cost(&outer, &m, None, false, 0.0);
        assert!(close(s, 1.60) && (t - 62.42).abs() < 0.15, "{s} {t}");
    }

    #[test]
    fn a_memoize_keyed_by_two_vars_of_one_table() {
        // PostgreSQL 15.19 (RP-916): `r8 left join k on r8.a < k.a and r8.s
        // > k.a`, r8 1,000 rows of 7 and 13 values, is a Nested Loop
        // (0.29..1648.71) over a Memoize (0.29..2.54) of k's Index Scan
        // (0.28..2.53, 111 rows): 7 * 13 = 91 keys, under the tenth of the
        // table two Vars are clamped to. The inputs are as EXPLAIN rounds
        // them.
        let outer = InPath::scan(0.0, 16.0, 1000.0, None);
        let inner = InPath {
            req_outer: 2,
            indexed: true,
            ..InPath::scan(0.28, 2.53, 111.0, None)
        };
        let key = MemoKey {
            ndistinct: 91.0,
            max_ndistinct: 13.0,
            vars: 2,
            default: false,
            tuples: 1000.0,
            rel_rows: 1000.0,
        };
        let m = memoize(&inner, &key, 1000.0, 7);
        assert!(close(m.startup, 0.29) && close(m.total, 2.54), "{m:?}");
        let (s, t) = nestloop_cost(&outer, &m, None, false, 0.0);
        assert!(close(s, 0.29) && (t - 1648.71).abs() < 0.5, "{s} {t}");
        // Ten times the keys are clamped to the tenth: 100.
        let many = MemoKey {
            ndistinct: 910.0,
            ..key
        };
        let (_, t_many) =
            nestloop_cost(&outer, &memoize(&inner, &many, 1000.0, 7), None, false, 0.0);
        let hundred = MemoKey {
            ndistinct: 100.0,
            ..key
        };
        let (_, t_hundred) = nestloop_cost(
            &outer,
            &memoize(&inner, &hundred, 1000.0, 7),
            None,
            false,
            0.0,
        );
        assert_eq!(t_many, t_hundred);
    }

    #[test]
    fn a_limit_takes_the_path_its_rows_cost_least() {
        // `lm0 join lm1 join lm2 limit 5`, 212,242 rows: the nested loop
        // over Materialize (0.00..699250.20) under a Limit costs 16.47,
        // beside the hash joins' startup.
        let nest = JoinChoice {
            combo: 0,
            method: JoinMethod::Other,
            startup: 0.0,
            total: 699_250.20,
            class: None,
            a_path: 0,
            b_path: 0,
            rows: 212_242.0,
            rescan: (0.0, 699_250.20),
            req_outer: 0,
            memoized: false,
            hash: false,
        };
        let hash = JoinChoice {
            startup: 120.0,
            total: 5000.0,
            method: JoinMethod::HashOuterA,
            ..nest
        };
        assert_eq!(limit_choice(&[hash, nest], 212_242.0, 5.0, 0.0), Some(1));
        assert_eq!(
            limit_choice(&[hash, nest], 212_242.0, 50_000.0, 0.0),
            Some(0)
        );
    }

    #[test]
    fn a_sort_under_a_limit_is_bounded() {
        // 2,040 rows of 8 bytes under LIMIT 5: a bounded heap,
        // N log2 2K comparisons.
        let (s, t) = cost_sort(30.40, 2040.0, 8, Some(5.0));
        let expect = 30.40 + 2.0 * CPU_OPERATOR_COST * 2040.0 * 10f64.log2();
        assert!(close(s, expect) && close(t, expect + CPU_OPERATOR_COST * 2040.0));
        // Whole: a quicksort, 142.54 as before.
        let (s, _) = cost_sort(30.40, 2040.0, 8, None);
        assert!(close(s, 142.54), "{s}");
    }

    #[test]
    fn a_join_parameterized_by_an_outer_table_is_kept_where_one_is_needed() {
        // `lm0 LEFT JOIN (lm1 LEFT JOIN lm2 ...)`: the relation {lm1, lm2}
        // may be parameterized by lm0 (bit 1), which the outer join keeps
        // from joining lm1 alone first (`param_source_rels`). lm1 has a
        // scan parameterized by lm0 of 2 rows; lm2 a sequential scan.
        let lm1 = [
            InPath::scan(0.0, 30.40, 2040.0, None),
            InPath {
                req_outer: 1,
                indexed: true,
                ..InPath::scan(0.15, 0.19, 2.0, None)
            },
        ];
        let lm2 = [InPath::scan(0.0, 30.40, 2040.0, None)];
        let side = JoinSide {
            rows: 2040.0,
            tuples: 2040.0,
            rel_rows: 2040.0,
            width: Some(8),
            ..plain()
        };
        let rel = |paths: &'static [InPath], set: u32| RelPaths {
            side,
            paths,
            cheapest_total: 0,
            cheapest_startup: 0,
            set,
            width: 8,
            unique: false,
            key_table: set,
        };
        let lm1: &'static [InPath] = Box::leak(Box::new(lm1));
        let lm2: &'static [InPath] = Box::leak(Box::new(lm2));
        let (a, b) = (rel(lm1, 2), rel(lm2, 4));
        let rows = join_rows(&side, &side, true);
        let mut kept = JoinRel::new(true);
        kept.add_paths_general(
            0,
            Some(2),
            Some(2),
            (false, false),
            &|_| false,
            &a,
            &b,
            true,
            rows,
            1,
        );
        // The parameterized paths' rows: lm1's 2 through the LEFT join's
        // clause, at least the preserved side's (`calc_joinrel_size_estimate`).
        let param: Vec<JoinChoice> = kept
            .pathlist()
            .into_iter()
            .filter(|p| p.req_outer == 1)
            .collect();
        assert!(!param.is_empty());
        assert!(param.iter().all(|p| p.rows == 20.0), "{param:?}");
        // With no outer join to need it, none is made.
        let mut none = JoinRel::new(true);
        none.add_paths_general(
            0,
            Some(2),
            Some(2),
            (false, false),
            &|_| false,
            &a,
            &b,
            true,
            rows,
            0,
        );
        assert!(none.pathlist().iter().all(|p| p.req_outer == 0));
    }

    /// PostgreSQL 15.20, `n FULL JOIN n n2 ON n.a = n2.a + 1` over a table
    /// never analysed (1,270 rows a side estimated, width 36, scans
    /// 0.00..22.70): `Merge Full Join (cost=176.34..327.01 rows=8064)` of
    /// two Sorts (88.17..91.35), the merge's tuples `approx_tuple_count`'s
    /// 8064.500000000001, the selectivity multiplied first, which rounds
    /// up (RP-1297).
    #[test]
    fn a_full_merge_on_an_expression_key_counts_its_tuples_selectivity_first() {
        let side = JoinSide {
            rows: 1270.0,
            tuples: 1270.0,
            rel_rows: 1270.0,
            scan: (0.0, 22.70),
            startup_scan: (0.0, 22.70),
            width: Some(36),
            ..plain()
        };
        let a: &'static [InPath] = Box::leak(Box::new([InPath::scan(0.0, 22.70, 1270.0, None)]));
        let b: &'static [InPath] = Box::leak(Box::new([InPath::scan(0.0, 22.70, 1270.0, None)]));
        let rel = |paths: &'static [InPath], side: JoinSide, set: u32| RelPaths {
            side,
            paths,
            cheapest_total: 0,
            cheapest_startup: 0,
            set,
            width: 36,
            unique: false,
            key_table: set,
        };
        let (ra, rb) = (
            rel(a, side, 1),
            rel(
                b,
                JoinSide {
                    key_ops: 1.0,
                    ..side
                },
                2,
            ),
        );
        let rows = full_join_rows(&ra.side, &rb.side);
        assert_eq!(rows, 8064.0);
        let mut full = JoinRel::new(false);
        full.add_full_paths_general(0, Some(2), Some(2), &ra, &rb, rows, None, None);
        let (i, _) = full.set_cheapest().expect("paths");
        let best = full.pathlist()[i];
        assert!(
            matches!(best.method, JoinMethod::MergeFullA { .. }),
            "{best:?}"
        );
        assert!(
            close(best.startup, 176.34) && close(best.total, 327.01),
            "{best:?}"
        );
        let plan = full
            .merge_plan(&best, &ra, &rb, false)
            .expect("a merge plan");
        assert!(close(plan.outer_sort.0, 88.17) && close(plan.outer_sort.1, 91.35));
        assert!(close(plan.inner_sort.0, 88.17) && plan.material.is_none());
        // Beside a join filter of one operator and `DEFAULT_INEQ_SEL` only
        // the hash joins are paths (`explain select * from n full join n n2
        // on n.a + 1 = n2.a and n.b < n2.b` is 15.20's `Hash Full Join
        // (cost=38.58..568.49 rows=2688 width=72)`, RP-1240).
        let mut filtered = JoinRel::new(false);
        let join_filter = Some((CPU_OPERATOR_COST, 1.0 / 3.0));
        filtered.add_full_paths_general(0, Some(2), Some(2), &ra, &rb, 2688.0, join_filter, None);
        assert!(filtered
            .pathlist()
            .iter()
            .all(|p| matches!(p.method, JoinMethod::HashFullA | JoinMethod::HashFullB)));
        let (i, _) = filtered.set_cheapest().expect("paths");
        let best = filtered.pathlist()[i];
        assert!(
            close(best.startup, 38.58) && close(best.total, 568.49),
            "{best:?}"
        );
    }
}

#[cfg(test)]
mod memoize_tests {
    use super::*;

    /// Thirty calls of three values over a one-row scan costing
    /// `0.275..1.6333`: PostgreSQL 15.20's nested loop over it is 8.415,
    /// printed 8.42, which an unfused sum falls short of (RP-1447).
    #[test]
    fn a_rescan_is_fused_as_postgres_sums_it() {
        let io = 5.0 * 4.0 / 30.0;
        let index = 2.0f64.mul_add(0.005, io) + 0.025 + 0.25;
        let run = index - 0.275 + io + 0.015;
        let scan = InPath::scan(0.275, 0.275 + run, 1.0, None);
        let key = MemoKey {
            default: false,
            ndistinct: 3.0,
            max_ndistinct: 3.0,
            vars: 1,
            tuples: 30.0,
            rel_rows: 30.0,
        };
        let memo = memoize(&scan, &key, 30.0, 7);
        let outer = InPath::scan(0.0, 1.3, 30.0, None);
        let (_, total) = nestloop_cost(&outer, &memo, None, false, 0.0);
        assert_eq!(format!("{total:.2}"), "8.42");
    }
}
