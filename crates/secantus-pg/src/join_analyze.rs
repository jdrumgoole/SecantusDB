//! EXPLAIN ANALYZE's counts below a join (RP-386): each child's `actual
//! rows` and `loops`, a parameterized inner index-only scan's `Heap
//! Fetches`, a nested loop's `Rows Removed by Join Filter` and a Hash
//! node's `Buckets / Batches / Memory Usage`, as PostgreSQL 15.19's
//! instrumentation counts them while it runs the plan.
//!
//! This server does not run the plan node by node, so each count is
//! derived from the rows each scan reads, and checked against the rows
//! the statement produced: a plan this cannot account for exactly keeps
//! its children unannotated, as before, rather than print a guess.

use super::*;
use crate::explain::{HashInfo, PlanNode};

/// What one table's scan did with its per-row qual while EXPLAIN ANALYZE
/// ran the statement (RP-1778): the rows the qual was evaluated for, those
/// it kept, and whether a Limit stopped the scan once it had them. The
/// run's own count (`InstrCountFiltered1`), so a volatile qual is counted
/// as it answered, not as it would answer again.
#[derive(Debug, Clone)]
pub(crate) struct ScanRun {
    pub(crate) table: String,
    pub(crate) residual: secantus_pgplan::ColumnExpr,
    pub(crate) evaluated: usize,
    pub(crate) kept: usize,
    pub(crate) stopped: bool,
}

thread_local! {
    /// `Some` while EXPLAIN ANALYZE runs its statement: each per-row qual
    /// a table scan evaluated, in the order the scans finished.
    static SCAN_RUNS: std::cell::RefCell<Option<Vec<ScanRun>>> =
        const { std::cell::RefCell::new(None) };
}

/// Note a scan's run, when EXPLAIN ANALYZE is counting.
pub(crate) fn record_scan_run(run: ScanRun) {
    SCAN_RUNS.with(|r| {
        if let Some(runs) = r.borrow_mut().as_mut() {
            runs.push(run);
        }
    });
}

/// Run `f` with scan runs recorded; the runs it made.
pub(crate) fn recording_scan_runs<T>(f: impl FnOnce() -> T) -> (T, Vec<ScanRun>) {
    let outer = SCAN_RUNS.with(|r| r.borrow_mut().replace(Vec::new()));
    let out = f();
    let runs = SCAN_RUNS.with(|r| std::mem::replace(&mut *r.borrow_mut(), outer));
    (out, runs.unwrap_or_default())
}

/// `HJTUPLE_OVERHEAD`: `MAXALIGN(sizeof(HashJoinTupleData))`.
const HJTUPLE_OVERHEAD: usize = 16;
/// `MAXALIGN(SizeofMinimalTupleHeader)`.
const MINIMAL_HEADER: usize = 16;
/// `sizeof(HashJoinTuple)`, a bucket's pointer.
const BUCKET_POINTER: usize = 8;
/// `MaxAllocSize`.
const MAX_ALLOC: usize = 0x3fff_ffff;

/// An Index Cond's outer operand: `alias.column`, offset 0, or
/// `(alias.column + n)` / `(alias.column - n)` for an integer `n`.
fn outer_operand(s: &str) -> Option<(&str, i64)> {
    let Some(inner) = s.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return (!s.contains([' ', '('])).then_some((s, 0));
    };
    let mut parts = inner.split(' ');
    let (Some(col), Some(op), Some(n), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if col.contains('(') {
        return None;
    }
    let n: i64 = n.parse().ok()?;
    match op {
        "+" => Some((col, n)),
        "-" => Some((col, -n)),
        _ => None,
    }
}

/// A plain scan leaf of the plan: its table and the alias its join names.
fn leaf_relation(n: &PlanNode) -> Option<(String, String)> {
    if !n.children.is_empty() {
        return None;
    }
    let prop = |k: &str| n.props.iter().find(|(p, _)| p == k).map(|(_, v)| v.clone());
    let table = prop("Relation Name")?;
    let alias = prop("Alias").unwrap_or_else(|| table.clone());
    Some((table, alias))
}

/// A Seq Scan leaf with no quals: it returns every row of its table.
fn bare_seq_scan(n: &PlanNode) -> Option<(String, String)> {
    if !n.name.starts_with("Seq Scan on ") || !n.details.is_empty() {
        return None;
    }
    leaf_relation(n)
}

/// A Seq Scan leaf with no quals, or with only a Filter (RP-390).
fn filtered_seq_scan(n: &PlanNode) -> Option<(String, String)> {
    match n.details.as_slice() {
        [] => bare_seq_scan(n),
        [(label, _)] if label == "Filter" && n.name.starts_with("Seq Scan on ") => leaf_relation(n),
        _ => None,
    }
}

/// A join key's value as a hash table compares it; `None` for NULL, and
/// for a type this does not compare.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Key {
    Int(i64),
    Float(u64),
    Text(String),
}

fn key_of(v: Option<&Bson>) -> Option<Option<Key>> {
    Some(match v {
        None | Some(Bson::Null) => None,
        Some(Bson::Int32(n)) => Some(Key::Int(i64::from(*n))),
        Some(Bson::Int64(n)) => Some(Key::Int(*n)),
        Some(Bson::Double(d)) if d.fract() == 0.0 && d.abs() < 9.0e15 => Some(Key::Int(*d as i64)),
        Some(Bson::Double(d)) if !d.is_nan() => Some(Key::Float((*d + 0.0).to_bits())),
        Some(Bson::String(s)) => Some(Key::Text(s.clone())),
        Some(_) => return None,
    })
}

/// A row's hash key: its key field's value, or the key expression's over
/// it (RP-1033), evaluated as the Hash and the join evaluate their hash
/// keys (`ExecHashGetHashValue`). `None` where it errors.
fn hash_key_of(d: &Document, k: &crate::scan_estimate::HashKey) -> Option<Option<Key>> {
    let Some((name, expr)) = &k.expr else {
        return key_of(d.get(&k.field));
    };
    let mut row = Document::new();
    row.insert(name.clone(), d.get(&k.field).cloned().unwrap_or(Bson::Null));
    let v = secantus_pgplan::apply_row_expr(expr, &row).ok()?;
    key_of(Some(&v))
}

/// A number an index condition compares; `None` for NULL or a non-number.
fn number(v: Option<&Bson>) -> Option<f64> {
    match v? {
        Bson::Int32(n) => Some(f64::from(*n)),
        Bson::Int64(n) if n.unsigned_abs() < (1 << 53) => Some(*n as f64),
        Bson::Double(d) if !d.is_nan() => Some(*d),
        _ => None,
    }
}

/// `%.0f` of `total / loops`, as `ExplainNode` prints a rescanned node's
/// rows.
fn per_loop(total: usize, loops: usize) -> usize {
    let avg = total as f64 / loops as f64;
    format!("{avg:.0}").parse().unwrap_or(0)
}

/// `ExecChooseHashTableSize`'s bucket count for a single-batch table of
/// `ntuples` rows `width` wide, `None` where it would take several
/// batches (not modelled).
fn initial_buckets(ntuples: f64, width: i64, hash_table_bytes: usize) -> Option<usize> {
    let ntuples = if ntuples <= 0.0 { 1000.0 } else { ntuples };
    let width = usize::try_from(width).ok()?;
    let tupsize = HJTUPLE_OVERHEAD + MINIMAL_HEADER + width.div_ceil(8) * 8;
    let inner_rel_bytes = ntuples * tupsize as f64;
    // The skew table's 2% (`SKEW_HASH_MEM_PERCENT`) comes off the budget
    // where a skew MCV fits in it.
    let skew_bytes = hash_table_bytes * 2 / 100;
    let skew_mcvs = skew_bytes / (tupsize + 8 * 8 + 4 + 16);
    let hash_table_bytes = if skew_mcvs > 0 {
        hash_table_bytes - skew_bytes
    } else {
        hash_table_bytes
    };
    let mut max_pointers = (hash_table_bytes / BUCKET_POINTER).min(MAX_ALLOC / BUCKET_POINTER);
    let pow2 = max_pointers.next_power_of_two();
    if max_pointers != pow2 {
        max_pointers = pow2 / 2;
    }
    max_pointers = max_pointers.min((i32::MAX as usize) / 2 + 1);
    let dbuckets = ntuples.ceil().min(max_pointers as f64) as usize;
    let nbuckets = dbuckets.max(1024).next_power_of_two();
    let bucket_bytes = BUCKET_POINTER * nbuckets;
    if inner_rel_bytes + bucket_bytes as f64 > hash_table_bytes as f64 {
        return None;
    }
    Some(nbuckets)
}

/// The hash table `ExecHashTableInsert` builds from tuples of these
/// `t_len`s, then `MultiExecPrivateHash`'s bucket array: `None` where it
/// would have to add batches.
fn build_hash(lens: &[usize], nbuckets: usize, space_allowed: usize) -> Option<HashInfo> {
    let mut optimal = nbuckets;
    let mut used = 0usize;
    let mut peak = 0usize;
    for (i, len) in lens.iter().enumerate() {
        // The tuples inserted before this one: `MultiExecPrivateHash`
        // counts a tuple in `totalTuples` only once its insert returns.
        let ntuples = i;
        if ntuples > optimal
            && optimal <= (i32::MAX as usize) / 2
            && optimal * 2 <= MAX_ALLOC / BUCKET_POINTER
        {
            optimal *= 2;
        }
        used += HJTUPLE_OVERHEAD + len;
        peak = peak.max(used);
        if used + optimal * BUCKET_POINTER > space_allowed {
            return None;
        }
    }
    used += optimal * BUCKET_POINTER;
    peak = peak.max(used);
    Some(HashInfo {
        buckets: optimal,
        original_buckets: nbuckets,
        batches: 1,
        original_batches: 1,
        peak_bytes: peak,
    })
}

/// `INITIAL_MEMTUPSIZE`: `Max(1024, ALLOCSET_SEPARATE_THRESHOLD /
/// sizeof(SortTuple) + 1)`.
const INITIAL_MEMTUPSIZE: usize = 1024;
/// `sizeof(SortTuple)`.
const SORT_TUPLE: usize = 24;
/// `ALLOC_CHUNKHDRSZ`: the memtuples array is an aset.c chunk of its own,
/// past `allocChunkLimit`.
const ALLOC_CHUNKHDRSZ: usize = 16;
/// `Generation_CHUNKHDRSZ`: an unbounded sort keeps its tuples in a
/// generation.c context (`tuplesort_begin_common`).
const GENERATION_CHUNKHDRSZ: usize = 24;
/// `MaxAllocHugeSize`.
const MAX_ALLOC_HUGE: usize = usize::MAX / 2;

/// `ALLOC_CHUNK_LIMIT`: an aset.c palloc past it is a block of its own.
const ALLOC_CHUNK_LIMIT: usize = 8192;

/// A single-table Sort's tuple (`prepare_sort_from_pathkeys`): the select
/// list's columns, then each ORDER BY key it does not name, in key order
/// -- a stored column, or an expression's value as a column of the
/// expression's type. Once a computed column is laid out, a stored one
/// after it is laid out as a computed one too, so the order stays the
/// target list's. The Sort asks its scan for these columns alone
/// (`CP_SMALL_TLIST`). Over a join (`projected`) the tuple is the join's
/// projection, its datums laid out whole where a table would toast them.
#[derive(Clone)]
pub(crate) struct SortTuple {
    def: TableDef,
    fields: Vec<String>,
    /// Each later column, read from the row by its field.
    junk: Vec<(secantus_pgcatalog::Column, String)>,
    /// One pass-by-value column on one key is a datum sort
    /// (`ExecInitSort`): no tuple memory.
    pub(crate) datum: bool,
    projected: bool,
}

impl SortTuple {
    /// `sel`'s Sort tuple over `def`: a table's, or with `projected` a
    /// join's output columns. A computed column of the select list is a
    /// column of its expression's type, computed below the Sort
    /// (`sel.sort_input`, `materialise_sort_input`); `None` where one is
    /// postponed above it, whose tuple holds the columns it reads instead
    /// (not modelled).
    pub(crate) fn of(
        sel: &secantus_pgplan::Select,
        def: &TableDef,
        projected: bool,
    ) -> Option<SortTuple> {
        let mut fields: Vec<String> = Vec::new();
        let mut junk: Vec<(secantus_pgcatalog::Column, String)> = Vec::new();
        // The stored columns in the tuple, which a plain key naming one
        // matches. A computed column's field is not its own (it names a
        // column the expression reads): a key is that column only through
        // `sel.order_targets`.
        let mut names: Vec<&String> = Vec::new();
        // A stored column: laid out as a computed one once one is, so the
        // order stays the target list's. A key `def` lacks leaves the
        // tuple unsized (`len`).
        let stored = |field: &String,
                      fields: &mut Vec<String>,
                      junk: &mut Vec<(secantus_pgcatalog::Column, String)>| {
            match def.columns.iter().find(|c| c.field() == *field) {
                Some(c) if !junk.is_empty() => junk.push((c.clone(), field.clone())),
                _ => fields.push(field.clone()),
            }
        };
        for (i, (_, f)) in sel.columns.iter().enumerate() {
            match sel.casts.get(i).and_then(Option::as_ref) {
                None => {
                    stored(f, &mut fields, &mut junk);
                    names.push(f);
                }
                Some(e) if sel.sort_input.get(i) == Some(&true) => junk.push((
                    secantus_pgcatalog::Column::new(
                        "",
                        secantus_pgplan::column_expr_type(e),
                        false,
                    ),
                    crate::sort_input_key(i),
                )),
                Some(_) => return None,
            }
        }
        for (j, k) in sel.order.iter().enumerate() {
            // A key written as an output column is that column.
            if sel.order_targets.get(j).copied().flatten().is_some() {
                continue;
            }
            if let Some(e) = &k.expr {
                let ty = secantus_pgplan::column_expr_type(e);
                junk.push((
                    secantus_pgcatalog::Column::new("", ty, false),
                    k.field.clone(),
                ));
                names.push(&k.field);
            } else if !names.contains(&&k.field) {
                stored(&k.field, &mut fields, &mut junk);
                names.push(&k.field);
            }
        }
        let datum = match (fields.as_slice(), junk.as_slice()) {
            ([f], []) => def
                .columns
                .iter()
                .find(|c| c.field() == *f)
                .is_some_and(|c| heap::type_byval(&c.pg_type)),
            ([], [(c, _)]) => heap::type_byval(&c.pg_type),
            _ => false,
        } && sel.order.len() == 1;
        Some(SortTuple {
            def: def.clone(),
            fields,
            junk,
            datum,
            projected,
        })
    }

    /// The fields of a row the tuple reads.
    pub(crate) fn fields(&self) -> impl Iterator<Item = &String> {
        self.fields.iter().chain(self.junk.iter().map(|(_, f)| f))
    }

    /// The tuple's length for row `d` (`heap::minimal_tuple_len_with`),
    /// its computed keys already in it; `None` for one the table would
    /// toast (not modelled), or a field `def` lacks.
    pub(crate) fn len(&self, d: &Document) -> Option<usize> {
        if self.projected {
            return heap::minimal_tuple_len_projected(&self.def, d, &self.fields, &self.junk);
        }
        let computed: Vec<(secantus_pgcatalog::Column, Option<Bson>)> = self
            .junk
            .iter()
            .map(|(c, field)| (c.clone(), d.get(field.as_str()).cloned()))
            .collect();
        heap::minimal_tuple_len_with(&self.def, d, &self.fields, &computed)
    }

    /// The memory tuplesort charges for row `d` in an unbounded sort
    /// (`copytup_heap`'s USEMEM of a generation.c chunk), or `None` where
    /// [`Self::len`] is.
    pub(crate) fn space(&self, d: &Document) -> Option<usize> {
        if self.datum {
            return Some(0);
        }
        self.len(d)
            .map(|l| chunk_space(l, TupleContext::Generation))
    }
}

/// Whether an unbounded tuplesort of tuples of these chunk spaces, in
/// this order, goes to tape with `work_mem_kb` (`tuplesort_run`).
pub(crate) fn tuplesort_spills(spaces: &[usize], work_mem_kb: usize) -> bool {
    tuplesort_run(spaces, work_mem_kb, None).is_none()
}

/// The memory context a tuplesort keeps its tuples in
/// (`tuplesort_begin_common`): an aset.c one where the sort may be bounded
/// (`TUPLESORT_ALLOWBOUNDED`, a Sort under a LIMIT), a generation.c one
/// otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TupleContext {
    Generation,
    AllocSet,
}

/// `GetMemoryChunkSpace` of a `len`-byte palloc in that context: aset.c
/// rounds a small chunk up to a power of two (`AllocSetFreeIndex`, 8 at
/// least), generation.c to `MAXALIGN`.
fn chunk_space(len: usize, ctx: TupleContext) -> usize {
    match ctx {
        TupleContext::Generation => ((len + 7) & !7) + GENERATION_CHUNKHDRSZ,
        TupleContext::AllocSet if len > ALLOC_CHUNK_LIMIT => ((len + 7) & !7) + ALLOC_CHUNKHDRSZ,
        TupleContext::AllocSet => len.max(8).next_power_of_two() + ALLOC_CHUNKHDRSZ,
    }
}

/// A tuplesort's comparator over its input positions, in sort order.
type SortCmp<'a> = &'a mut dyn FnMut(usize, usize) -> std::cmp::Ordering;

/// What a tuplesort held once its input was in: `maxSpace`, and whether it
/// finished as a bounded heap (`boundUsed`, `top-N heapsort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SortRun {
    space: usize,
    top_n: bool,
}

/// The bytes an unbounded tuplesort holds once its input is in
/// (`allowedMem - availMem`, the `maxSpace` `show_sort_info` prints),
/// given each tuple's `t_len` -- or none, for a sort of pass-by-value
/// datums, which keeps each in its SortTuple (`tuplesort_putdatum`) --
/// and `work_mem` in kB. `None` where it would spill to tape (an external
/// merge, not modelled).
fn tuplesort_space(lens: &[usize], datums: usize, work_mem_kb: usize) -> Option<usize> {
    let spaces: Vec<usize> = if lens.is_empty() {
        vec![0; datums]
    } else {
        lens.iter()
            .map(|l| chunk_space(*l, TupleContext::Generation))
            .collect()
    };
    tuplesort_run(&spaces, work_mem_kb, None).map(|r| r.space)
}

/// A tuplesort fed tuples of these chunk spaces in this order (0 for a
/// pass-by-value datum), and `work_mem` in kB. `bound` is the tuples a
/// LIMIT above needs (`tuplesort_set_bound`), with the sort's comparator
/// over input positions. `None` where it would go to tape. Transcribes
/// `tuplesort_begin_common`, `copytup_heap`'s `USEMEM`, `puttuple_common`,
/// `grow_memtuples`, `make_bounded_heap` -- which, replacing its heap's top,
/// does not free the tuple it displaces -- and the bounded state's
/// discards, each of which does.
fn tuplesort_run(
    spaces: &[usize],
    work_mem_kb: usize,
    mut bound: Option<(usize, SortCmp<'_>)>,
) -> Option<SortRun> {
    use std::cmp::Ordering;
    let allowed = work_mem_kb.max(64) as i64 * 1024;
    let mut avail = allowed;
    let mut memtupsize = INITIAL_MEMTUPSIZE;
    let mut grow = true;
    avail -= memtuples_space(memtupsize);
    // The tuples held, as input positions: the unsorted array, then the
    // bounded heap (largest first, `reversedirection`).
    let mut held: Vec<usize> = Vec::new();
    let mut heap: Option<Vec<usize>> = None;
    for (i, space) in spaces.iter().enumerate() {
        avail -= *space as i64;
        if let (Some(h), Some((_, cmp))) = (heap.as_mut(), bound.as_mut()) {
            // `TSS_BOUNDED`: discard the new tuple where it sorts no
            // earlier than the heap's top (the heap compares reversed),
            // else the top, replacing it.
            if cmp(h[0], i) != Ordering::Greater {
                avail += *space as i64;
            } else {
                avail += spaces[h[0]] as i64;
                heap_replace_top(h, i, &mut |a, b| cmp(b, a));
            }
            continue;
        }
        let count = held.len();
        if count >= memtupsize - 1 && grow {
            grow_memtuples(&mut memtupsize, &mut grow, allowed, &mut avail);
        }
        held.push(i);
        let count = held.len();
        if let Some((b, cmp)) = bound.as_mut() {
            if count > *b * 2 || (count > *b && avail < 0) {
                // `make_bounded_heap`.
                let mut rev = |a: usize, c: usize| cmp(c, a);
                let mut h: Vec<usize> = Vec::with_capacity(*b);
                for &t in &held {
                    if h.len() < *b {
                        heap_insert(&mut h, t, &mut rev);
                    } else if rev(t, h[0]) != Ordering::Greater {
                        avail += spaces[t] as i64;
                    } else {
                        heap_replace_top(&mut h, t, &mut rev);
                    }
                }
                heap = Some(h);
                continue;
            }
        }
        // Past the array or the memory, the sort goes to tape.
        if count >= memtupsize || avail < 0 {
            return None;
        }
    }
    Some(SortRun {
        space: usize::try_from(allowed - avail).ok()?,
        top_n: heap.is_some(),
    })
}

/// `GetMemoryChunkSpace` of a memtuples array of `n` SortTuples: an aset.c
/// chunk of its own, past `allocChunkLimit`.
fn memtuples_space(n: usize) -> i64 {
    ((n * SORT_TUPLE + 7) & !7) as i64 + ALLOC_CHUNKHDRSZ as i64
}

/// `grow_memtuples`, called with one slot left: the array doubled while
/// the memory used is no more than what is left, else grown once by the
/// ratio of the two and then no more; `grow` cleared where it may not grow
/// (`noalloc`).
fn grow_memtuples(memtupsize: &mut usize, grow: &mut bool, allowed: i64, avail: &mut i64) {
    let used = allowed - *avail;
    let mut new = if used <= *avail {
        if *memtupsize < (i32::MAX as usize) / 2 {
            *memtupsize * 2
        } else {
            *grow = false;
            i32::MAX as usize
        }
    } else {
        *grow = false;
        let ratio = allowed as f64 / used as f64;
        ((*memtupsize as f64 * ratio).min(i32::MAX as f64)) as usize
    };
    if new <= *memtupsize {
        *grow = false;
        return;
    }
    if new >= MAX_ALLOC_HUGE / SORT_TUPLE {
        new = MAX_ALLOC_HUGE / SORT_TUPLE;
        *grow = false;
    }
    if *avail < ((new - *memtupsize) * SORT_TUPLE) as i64 {
        *grow = false;
    } else {
        *avail += memtuples_space(*memtupsize);
        *memtupsize = new;
        *avail -= memtuples_space(*memtupsize);
    }
}

/// `BLCKSZ`: a tape's buffer (`TAPE_BUFFER_OVERHEAD`), and a thirty-second
/// of an input tape's merge workspace (`MERGE_BUFFER_SIZE`).
const BLCKSZ: usize = 8192;
/// `MINORDER` and `MAXORDER`: the bounds of a merge's order.
const MINORDER: usize = 6;
const MAXORDER: usize = 500;

/// An unbounded tuplesort's memory as it takes its tuples, in PostgreSQL
/// 15's order (`copytup_heap`'s `USEMEM`, `puttuple_common`,
/// `grow_memtuples`, `inittapes`, `dumptuples`): it says where each run
/// it writes to tape ends. A tuple's space is its chunk's
/// ([`SortTuple::space`]), or 0 for a pass-by-value datum.
pub(crate) struct TupleSortMem {
    allowed: i64,
    avail: i64,
    memtupsize: usize,
    grow: bool,
    /// `memtupcount`, and the space of the tuples it counts.
    count: usize,
    run_space: i64,
    /// `maxTapes`, once the sort has gone to tape (`TSS_BUILDRUNS`).
    max_tapes: Option<usize>,
}

impl TupleSortMem {
    /// A sort of `work_mem_kb` (`tuplesort_begin_common`: 64 kB at least).
    pub(crate) fn new(work_mem_kb: usize) -> Self {
        let allowed = work_mem_kb.max(64) as i64 * 1024;
        TupleSortMem {
            allowed,
            avail: allowed - memtuples_space(INITIAL_MEMTUPSIZE),
            memtupsize: INITIAL_MEMTUPSIZE,
            grow: true,
            count: 0,
            run_space: 0,
            max_tapes: None,
        }
    }

    /// Take one tuple of `space` bytes. True when the tuples taken since the
    /// last run (this one included) are now a run, which the caller sorts
    /// and writes to tape; their memory is then free again.
    pub(crate) fn put(&mut self, space: usize) -> bool {
        self.avail -= space as i64;
        // Only `TSS_INITIAL` grows the array.
        if self.max_tapes.is_none() && self.count >= self.memtupsize - 1 && self.grow {
            grow_memtuples(
                &mut self.memtupsize,
                &mut self.grow,
                self.allowed,
                &mut self.avail,
            );
        }
        self.count += 1;
        self.run_space += space as i64;
        if self.count < self.memtupsize && self.avail >= 0 {
            return false;
        }
        if self.max_tapes.is_none() {
            // `inittapes`: `tuplesort_merge_order`, and `inittapestate`'s
            // tape buffers, where they leave room for the tuples.
            let order = usize::try_from(self.allowed / (2 * BLCKSZ + 32 * BLCKSZ) as i64)
                .unwrap_or(0)
                .clamp(MINORDER, MAXORDER);
            let tape_space = (order * BLCKSZ) as i64;
            if tape_space + memtuples_space(self.memtupsize) < self.allowed {
                self.avail -= tape_space;
            }
            self.max_tapes = Some(order);
        }
        // `dumptuples`: `writetup_heap` frees each tuple it writes.
        self.avail += self.run_space;
        self.run_space = 0;
        self.count = 0;
        true
    }

    /// `maxTapes`, once the sort has gone to tape.
    pub(crate) fn max_tapes(&self) -> Option<usize> {
        self.max_tapes
    }
}

/// `tuplesort_heap_insert`: sift the new entry up.
fn heap_insert(
    h: &mut Vec<usize>,
    t: usize,
    cmp: &mut dyn FnMut(usize, usize) -> std::cmp::Ordering,
) {
    let mut j = h.len();
    h.push(t);
    while j > 0 {
        let i = (j - 1) >> 1;
        if cmp(t, h[i]) != std::cmp::Ordering::Less {
            break;
        }
        h[j] = h[i];
        j = i;
    }
    h[j] = t;
}

/// `tuplesort_heap_replace_top`: the new entry in the top's place, sifted
/// down.
fn heap_replace_top(
    h: &mut [usize],
    t: usize,
    cmp: &mut dyn FnMut(usize, usize) -> std::cmp::Ordering,
) {
    use std::cmp::Ordering;
    let n = h.len();
    let mut i = 0;
    loop {
        let mut j = 2 * i + 1;
        if j >= n {
            break;
        }
        if j + 1 < n && cmp(h[j], h[j + 1]) == Ordering::Greater {
            j += 1;
        }
        if cmp(t, h[j]) != Ordering::Greater {
            break;
        }
        h[i] = h[j];
        i = j;
    }
    h[i] = t;
}

/// What a Sort over a scan counted (RP-1296).
struct PlainSortCounts {
    /// The rows the Sort returned.
    fetched: usize,
    run: SortRun,
    /// The rows the scan read, and those its Filter kept.
    read: usize,
    kept: usize,
}

/// What `ExecMergeJoin` read from each side and returned.
#[derive(Debug, PartialEq, Eq)]
struct MergeReplay {
    outer: usize,
    inner: usize,
    rows: usize,
}

/// A merge join's flags (`ExecInitMergeJoin`).
#[derive(Clone, Copy)]
struct MergeKind {
    fill_outer: bool,
    fill_inner: bool,
    anti: bool,
    single_match: bool,
    skip_mark_restore: bool,
}

/// `ExecMergeJoin` over sides already sorted on their one key, ascending
/// with NULLs last (`None`), with no join filter and no qual: the tuples
/// it fetched from each side -- what their Sorts count, a tuple re-read
/// after `ExecRestrPos` once more -- and the rows it returned. `None`
/// where two keys do not compare, or the inner side never ran (its Sort
/// prints `never executed`, not modelled).
fn replay_merge_join(
    outer: &[Option<Bson>],
    inner: &[Option<Bson>],
    k: MergeKind,
) -> Option<MergeReplay> {
    #[derive(Clone, Copy)]
    enum St {
        InitOuter,
        InitInner,
        JoinTuples,
        NextInner,
        NextOuter,
        TestOuter,
        SkipTest,
        SkipOuterAdvance,
        SkipInnerAdvance,
        EndOuter,
        EndInner,
    }
    #[derive(PartialEq)]
    enum Eval {
        Matchable,
        NonMatchable,
        End,
    }
    // `MJEvalOuterValues` / `MJEvalInnerValues`: a NULL key sorted last
    // ends the join unless that side is filled.
    let eval = |side: &[Option<Bson>], at: Option<usize>, fill: bool| match at {
        None => Eval::End,
        Some(i) if side[i].is_some() => Eval::Matchable,
        Some(_) if fill => Eval::NonMatchable,
        Some(_) => Eval::End,
    };
    let cmp = |o: usize, i: usize| -> Option<std::cmp::Ordering> {
        secantus_pgplan::compare_values(outer[o].as_ref()?, inner[i].as_ref()?)
    };
    // Each side's cursor: the next tuple a fetch returns.
    let (mut op, mut ip) = (0usize, 0usize);
    let mut r = MergeReplay {
        outer: 0,
        inner: 0,
        rows: 0,
    };
    let mut inner_ran = false;
    let mut fetch_outer = |r: &mut MergeReplay| -> Option<usize> {
        (op < outer.len()).then(|| {
            op += 1;
            r.outer += 1;
            op - 1
        })
    };
    let fetch_inner = |r: &mut MergeReplay, ip: &mut usize, ran: &mut bool| -> Option<usize> {
        *ran = true;
        (*ip < inner.len()).then(|| {
            *ip += 1;
            r.inner += 1;
            *ip - 1
        })
    };
    let (mut outer_slot, mut inner_slot, mut marked): (Option<usize>, Option<usize>, usize) =
        (None, None, 0);
    // A fill (`MJFillOuter`) returns its row and resumes in the same
    // state with the tuple marked matched, so that state's fetch follows
    // at once: the row is counted and the flag reset here in one pass.
    let (mut matched_outer, mut matched_inner) = (false, false);
    let mut st = St::InitOuter;
    loop {
        match st {
            St::InitOuter => {
                outer_slot = fetch_outer(&mut r);
                match eval(outer, outer_slot, k.fill_outer) {
                    Eval::Matchable => st = St::InitInner,
                    Eval::NonMatchable => {
                        if k.fill_outer {
                            r.rows += 1;
                        }
                    }
                    Eval::End if k.fill_inner => {
                        st = St::EndOuter;
                        matched_inner = true;
                    }
                    Eval::End => break,
                }
            }
            St::InitInner => {
                inner_slot = fetch_inner(&mut r, &mut ip, &mut inner_ran);
                match eval(inner, inner_slot, k.fill_inner) {
                    Eval::Matchable => st = St::SkipTest,
                    Eval::NonMatchable => {
                        if k.fill_inner {
                            r.rows += 1;
                        }
                    }
                    Eval::End if k.fill_outer => {
                        st = St::EndInner;
                        matched_outer = false;
                    }
                    Eval::End => break,
                }
            }
            St::JoinTuples => {
                st = St::NextInner;
                matched_outer = true;
                matched_inner = true;
                if k.anti {
                    st = St::NextOuter;
                } else {
                    if k.single_match {
                        st = St::NextOuter;
                    }
                    r.rows += 1;
                }
            }
            St::NextInner => {
                if k.fill_inner && !matched_inner {
                    r.rows += 1;
                }
                inner_slot = fetch_inner(&mut r, &mut ip, &mut inner_ran);
                matched_inner = false;
                st = match eval(inner, inner_slot, k.fill_inner) {
                    Eval::Matchable => match cmp(outer_slot?, inner_slot?)? {
                        std::cmp::Ordering::Equal => St::JoinTuples,
                        std::cmp::Ordering::Less => St::NextOuter,
                        // "mergejoin input data is out of order"
                        std::cmp::Ordering::Greater => return None,
                    },
                    Eval::NonMatchable => St::NextOuter,
                    Eval::End => {
                        inner_slot = None;
                        St::NextOuter
                    }
                };
            }
            St::NextOuter => {
                if k.fill_outer && !matched_outer {
                    r.rows += 1;
                }
                outer_slot = fetch_outer(&mut r);
                matched_outer = false;
                match eval(outer, outer_slot, k.fill_outer) {
                    Eval::Matchable => st = St::TestOuter,
                    Eval::NonMatchable => st = St::NextOuter,
                    Eval::End if k.fill_inner && inner_slot.is_some() => st = St::EndOuter,
                    Eval::End => break,
                }
            }
            St::TestOuter => match cmp(outer_slot?, marked)? {
                std::cmp::Ordering::Equal => {
                    if !k.skip_mark_restore {
                        // `ExecRestrPos`: the next fetch re-reads the
                        // tuple after the mark.
                        ip = marked + 1;
                        inner_slot = Some(marked);
                    }
                    st = St::JoinTuples;
                }
                std::cmp::Ordering::Greater => match eval(inner, inner_slot, k.fill_inner) {
                    Eval::Matchable => st = St::SkipTest,
                    Eval::NonMatchable => st = St::SkipInnerAdvance,
                    Eval::End if k.fill_outer => st = St::EndInner,
                    Eval::End => break,
                },
                std::cmp::Ordering::Less => return None,
            },
            St::SkipTest => match cmp(outer_slot?, inner_slot?)? {
                std::cmp::Ordering::Equal => {
                    // `ExecMarkPos` (unless skipped) and `MarkInnerTuple`.
                    marked = inner_slot?;
                    st = St::JoinTuples;
                }
                std::cmp::Ordering::Less => st = St::SkipOuterAdvance,
                std::cmp::Ordering::Greater => st = St::SkipInnerAdvance,
            },
            St::SkipOuterAdvance => {
                if k.fill_outer && !matched_outer {
                    r.rows += 1;
                }
                outer_slot = fetch_outer(&mut r);
                matched_outer = false;
                match eval(outer, outer_slot, k.fill_outer) {
                    Eval::Matchable => st = St::SkipTest,
                    Eval::NonMatchable => st = St::SkipOuterAdvance,
                    Eval::End if k.fill_inner && inner_slot.is_some() => st = St::EndOuter,
                    Eval::End => break,
                }
            }
            St::SkipInnerAdvance => {
                if k.fill_inner && !matched_inner {
                    r.rows += 1;
                }
                inner_slot = fetch_inner(&mut r, &mut ip, &mut inner_ran);
                matched_inner = false;
                match eval(inner, inner_slot, k.fill_inner) {
                    Eval::Matchable => st = St::SkipTest,
                    Eval::NonMatchable => st = St::SkipInnerAdvance,
                    Eval::End if k.fill_outer && outer_slot.is_some() => st = St::EndInner,
                    Eval::End => break,
                }
            }
            St::EndOuter => {
                if !matched_inner {
                    r.rows += 1;
                }
                inner_slot = fetch_inner(&mut r, &mut ip, &mut inner_ran);
                matched_inner = false;
                if inner_slot.is_none() {
                    break;
                }
            }
            St::EndInner => {
                if !matched_outer {
                    r.rows += 1;
                }
                outer_slot = fetch_outer(&mut r);
                matched_outer = false;
                if outer_slot.is_none() {
                    break;
                }
            }
        }
    }
    inner_ran.then_some(r)
}

/// A row's merge key: its key field's value, or the key expression's
/// over it, `None` for NULL; `Err` where the expression errors.
fn merge_key_of(d: &Document, k: &crate::scan_estimate::HashKey) -> Result<Option<Bson>, ()> {
    let v = match &k.expr {
        None => d.get(&k.field).cloned().unwrap_or(Bson::Null),
        Some((name, expr)) => {
            let mut row = Document::new();
            row.insert(name.clone(), d.get(&k.field).cloned().unwrap_or(Bson::Null));
            secantus_pgplan::apply_row_expr(expr, &row).map_err(|_| ())?
        }
    };
    Ok((!matches!(v, Bson::Null)).then_some(v))
}

impl PgHandler {
    /// Annotate a join's children with what running it counted (RP-386).
    /// `actual` is the rows the join itself returned.
    pub(crate) fn analyze_join_children(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) {
        if tree.children.len() != 2 {
            return;
        }
        if tree.name.starts_with("Hash") && tree.name.ends_with(" Join") {
            self.analyze_hash_join(tree, sel, actual);
        } else if tree.name.starts_with("Merge ") && tree.name.ends_with(" Join") {
            self.analyze_merge_join(tree, sel, actual);
        } else if tree.name.starts_with("Nested Loop") {
            if tree.children[1].name == "Materialize"
                && tree.children[1]
                    .children
                    .first()
                    .is_some_and(|j| j.children.len() == 2)
            {
                self.analyze_nest_over_join(tree, sel, actual);
            } else if tree.children[1].name == "Hash Join" {
                self.analyze_nest_into_param_hash(tree, sel, actual);
            } else if crate::explain::param_scan(&tree.children[1])
                .param_cond
                .is_some()
            {
                self.analyze_param_nest_loop(tree, sel, actual);
            } else {
                self.analyze_plain_nest_loop(tree, sel, actual);
            }
        }
    }

    /// An ungrouped Aggregate over a two-table join (RP-1675): the join
    /// node under it is counted as the join alone would be. The
    /// Aggregate's one row says nothing of the join's, so the join's
    /// select (`aggregate_join_select`, the one its plan was drawn from)
    /// runs again for its row count; `ExecAgg` with AGG_PLAIN pulls every
    /// row the join returns, so that count is the join's `actual rows`.
    /// Any other shape is left unannotated.
    pub(crate) fn analyze_aggregate_join(
        &self,
        tree: &mut PlanNode,
        agg: &secantus_pgplan::Aggregate,
    ) {
        if tree.name != "Aggregate" || tree.children.len() != 1 {
            return;
        }
        let join = &mut tree.children[0];
        if join.children.len() != 2 || !(join.name.ends_with(" Join") || join.name == "Nested Loop")
        {
            return;
        }
        let Some(sel) = Self::aggregate_join_select(agg) else {
            return;
        };
        let Ok((_, rows)) = self.rows_with_schema(&secantus_pgplan::Statement::Select(sel.clone()))
        else {
            return;
        };
        join.actual_rows = Some(rows.len());
        self.analyze_join_children(join, &sel, rows.len());
    }

    fn defined_table(&self, table: &str) -> Option<TableDef> {
        self.all_table_defs()
            .ok()?
            .into_iter()
            .find(|d| d.name == table)
    }

    /// A Sort over a Seq Scan of one table (bare or with its own Filter),
    /// at the top of the plan or under its Limit (RP-1296): the scan's
    /// rows and its Filter's removals, the rows the Sort returned -- all
    /// of them, or what the Limit fetched -- and its tuplesort's method and
    /// memory. The Sort stores the scan's target list: the select list's
    /// columns, then each ORDER BY column it does not name (resjunk).
    /// A shape this cannot account for exactly is left unannotated.
    pub(crate) fn analyze_plain_sort(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) {
        let under_limit = match tree.name.as_str() {
            "Sort" => false,
            "Limit" if tree.children.len() == 1 && tree.details.is_empty() => true,
            _ => return,
        };
        if under_limit != (sel.limit.is_some() || sel.offset > 0) {
            return;
        }
        let Some(c) = self.count_plain_sort(
            if under_limit { &tree.children[0] } else { tree },
            sel,
            actual,
        ) else {
            return;
        };
        let sort = if under_limit {
            let sort = &mut tree.children[0];
            sort.actual_rows = Some(c.fetched);
            sort
        } else {
            tree
        };
        sort.sort_space = Some(c.run.space);
        sort.sort_top_n = c.run.top_n;
        let scan = &mut sort.children[0];
        scan.removed_by_filter = (!scan.details.is_empty()).then(|| c.read - c.kept);
        scan.actual_rows = Some(c.kept);
    }

    /// A select list's set-returning calls in a ProjectSet over one
    /// table's Seq Scan, at the top of the plan (RP-1777): the scan's rows
    /// and those its Filter removed (`InstrCountFiltered1`). With no Limit
    /// above, `ExecProjectSet` pulls every row the scan returns, and the
    /// scan reads every live row of its table. The Filter is the WHERE,
    /// which reads the scan's columns alone (a set-returning call is
    /// refused there), evaluated again over each row under its joined-row
    /// keys; so one whose value could differ from the run's (a volatile
    /// call, a correlated subquery) is left uncounted, as is every other
    /// shape -- a ProjectSet between, whose rows are the calls' (one per
    /// nesting level), is left as drawn.
    pub(crate) fn analyze_project_set(&self, tree: &mut PlanNode, sel: &secantus_pgplan::Select) {
        if tree.name != "ProjectSet"
            || tree.children.len() != 1
            || sel.limit.is_some()
            || sel.offset > 0
            || !sel.order.is_empty()
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
        {
            return;
        }
        let Some(sub) = &sel.sub else {
            return;
        };
        let secantus_pgplan::Statement::JoinRows(j) = sub.plan.as_ref() else {
            return;
        };
        let secantus_pgplan::joins::JoinNode::Join {
            left,
            right,
            on: None,
            ..
        } = &j.tree
        else {
            return;
        };
        let secantus_pgplan::joins::JoinNode::Leaf { plan, columns, .. } = left.as_ref() else {
            return;
        };
        if !crate::explain::is_project_set_source(right) {
            return;
        }
        let secantus_pgplan::Statement::Select(leaf) = plan.as_ref() else {
            return;
        };
        let scan = &mut tree.children[0];
        let filtered = scan.details.iter().any(|(k, _)| k == "Filter");
        let unfiltered = leaf.filter.is_empty()
            && leaf.residual.is_none()
            && sel.filter.is_empty()
            && sel.residual.is_none();
        if !scan.name.starts_with("Seq Scan on ")
            || scan
                .details
                .iter()
                .any(|(k, _)| k != "Filter" && k != "Output")
            || filtered == unfiltered
        {
            return;
        }
        let Some((table, _)) = leaf_relation(scan) else {
            return;
        };
        let changeable = |r: &Option<secantus_pgplan::ColumnExpr>| {
            r.as_ref().is_some_and(|r| {
                secantus_pgplan::correlated::is_volatile(r)
                    || secantus_pgplan::correlated::has_correlated(r)
            })
        };
        if table != leaf.table
            || leaf.join.is_some()
            || leaf.sub.is_some()
            || leaf.series.is_some()
            || leaf.limit.is_some()
            || leaf.offset > 0
            || changeable(&leaf.residual)
            || changeable(&sel.residual)
            || self.defined_table(&table).is_none()
        {
            return;
        }
        // Each joined-row key's stored field: the leaf's output column's.
        let mut keyed_fields = Vec::with_capacity(columns.len());
        for (key, out) in columns {
            let Some((_, field)) = leaf.columns.iter().find(|(o, _)| o == out) else {
                return;
            };
            keyed_fields.push((key.clone(), field.clone()));
        }
        let Ok(docs) = self.table_docs(&table) else {
            return;
        };
        let empty = secantus_core::vars::Vars::new();
        let keeps = |d: &Document,
                     filter: &Document,
                     residual: &Option<secantus_pgplan::ColumnExpr>|
         -> Option<bool> {
            let in_sets = secantus_core::query::InSets::prepare(filter);
            let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
            if !secantus_core::query::matches(d, filter, &empty, None).ok()? {
                return Some(false);
            }
            match residual
                .as_ref()
                .map(|r| secantus_pgplan::apply_row_expr(r, d))
            {
                None | Some(Ok(Bson::Boolean(true))) => Some(true),
                Some(Ok(_)) => Some(false),
                Some(Err(_)) => None,
            }
        };
        let mut kept = 0usize;
        for d in &docs {
            match keeps(d, &leaf.filter, &leaf.residual) {
                Some(true) => {}
                Some(false) => continue,
                None => return,
            }
            let mut joined = Document::new();
            for (key, field) in &keyed_fields {
                joined.insert(key.clone(), d.get(field).cloned().unwrap_or(Bson::Null));
            }
            match keeps(&joined, &sel.filter, &sel.residual) {
                Some(true) => kept += 1,
                Some(false) => {}
                None => return,
            }
        }
        scan.actual_rows = Some(kept);
        if filtered {
            scan.removed_by_filter = docs.len().checked_sub(kept);
        }
    }

    /// A Seq Scan with no node above it but a Limit (RP-1304, RP-1776):
    /// its rows, and those its Filter removed (`InstrCountFiltered1`).
    /// With no Limit, `SeqNext` read every live row of its table and the
    /// Filter removed each one the statement did not return. Under a Limit
    /// it read in scan order until the Limit had its offset and count
    /// (`ExecLimit` pulls no row past them), or to the end. VERBOSE's
    /// `Output` changes neither count.
    pub(crate) fn analyze_plain_scan(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
        runs: &[ScanRun],
    ) {
        let only_output = |n: &PlanNode| n.details.iter().all(|(k, _)| k == "Output");
        let under_limit = tree.name == "Limit";
        if under_limit != (sel.limit.is_some() || sel.offset > 0)
            || (under_limit && (tree.children.len() != 1 || !only_output(tree) || sel.with_ties))
        {
            return;
        }
        let scan = if under_limit {
            &mut tree.children[0]
        } else {
            tree
        };
        let filtered = scan.details.iter().any(|(k, _)| k == "Filter");
        if !scan.name.starts_with("Seq Scan on ")
            || scan.details.iter().any(|(k, _)| k != "Filter" && k != "Output")
            || !(filtered || under_limit)
            // A Filter the plan prints must be the filter this applies.
            || filtered == (sel.filter.is_empty() && sel.residual.is_none())
        {
            return;
        }
        let Some((table, _)) = leaf_relation(scan) else {
            return;
        };
        if table != sel.table
            || sel.join.is_some()
            || sel.sub.is_some()
            || sel.series.is_some()
            || !sel.windows.is_empty()
            // A LockRows over the scan returns each row the scan does, but
            // for one it skips as locked (RP-1748).
            || sel
                .lock
                .is_some_and(|l| l.wait == secantus_pgplan::RowLockWait::SkipLocked)
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || self.defined_table(&table).is_none()
        {
            return;
        }
        let Ok(docs) = self.table_docs(&table) else {
            return;
        };
        if !under_limit {
            scan.removed_by_filter = docs.len().checked_sub(actual);
            return;
        }
        let (Ok(offset), Ok(limit)) = (
            usize::try_from(sel.offset),
            sel.limit.map(usize::try_from).transpose(),
        ) else {
            return;
        };
        let want = match limit {
            // A count of zero is `LIMIT_EMPTY`: the scan never runs.
            Some(0) => {
                scan.actual_rows = Some(0);
                scan.actual_loops = Some(0);
                return;
            }
            Some(l) => offset.saturating_add(l),
            None => usize::MAX,
        };
        // A per-row qual is counted as the run evaluated it, so a volatile
        // call (or a correlated subquery) is counted as it answered: the
        // scan read each row up to the last one the qual saw, or to the end
        // when the Limit did not stop it. The document filter beside it is
        // deterministic, and is matched again to place that row.
        let run = match &sel.residual {
            None => None,
            Some(r) => {
                let mut mine = runs.iter().filter(|x| x.table == table && x.residual == *r);
                match (mine.next(), mine.next()) {
                    (Some(x), None) => Some(x),
                    _ => return,
                }
            }
        };
        let empty = secantus_core::vars::Vars::new();
        let in_sets = secantus_core::query::InSets::prepare(&sel.filter);
        let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
        let (mut read, mut kept) = (0usize, 0usize);
        if let Some(run) = run {
            let mut seen = 0usize;
            for d in &docs {
                if run.stopped && seen == run.evaluated {
                    break;
                }
                read += 1;
                match secantus_core::query::matches(d, &sel.filter, &empty, None) {
                    Ok(true) => seen += 1,
                    Ok(false) => {}
                    Err(_) => return,
                }
            }
            if seen != run.evaluated {
                return;
            }
            kept = run.kept;
        } else {
            for d in &docs {
                if kept == want {
                    break;
                }
                read += 1;
                match secantus_core::query::matches(d, &sel.filter, &empty, None) {
                    Ok(true) => kept += 1,
                    Ok(false) => {}
                    Err(_) => return,
                }
            }
        }
        // The rows the Limit returned must be the ones this counted.
        if actual != kept.saturating_sub(offset) {
            return;
        }
        scan.actual_rows = Some(kept);
        scan.removed_by_filter = filtered.then_some(read - kept);
    }

    /// [`Self::analyze_plain_sort`]'s counts; `None` where any cannot be
    /// accounted for exactly.
    fn count_plain_sort(
        &self,
        sort: &PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) -> Option<PlainSortCounts> {
        if sort.name != "Sort" || sort.children.len() != 1 {
            return None;
        }
        let scan = &sort.children[0];
        let (table, _) = filtered_seq_scan(scan)?;
        if table != sel.table
            || sel.join.is_some()
            || sel.sub.is_some()
            || sel.series.is_some()
            || !sel.windows.is_empty()
            || sel.lock.is_some()
            || sel.residual.is_some()
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.casts.iter().any(Option::is_some)
            || sel.order.is_empty()
            // An expression key is evaluated again here, so one whose value
            // could differ from the run's is left uncounted.
            || sel.order.iter().filter_map(|k| k.expr.as_ref()).any(|e| {
                secantus_pgplan::correlated::is_volatile(e)
                    || secantus_pgplan::correlated::has_correlated(e)
            })
            // A Filter the plan prints must be the filter this applies.
            || scan.details.is_empty() != sel.filter.is_empty()
            || sel.limit == Some(0)
        {
            return None;
        }
        let def = self.defined_table(&table)?;
        let docs = self.table_docs(&table).ok()?;
        let read = docs.len();
        let docs: Vec<Document> = if sel.filter.is_empty() {
            docs
        } else {
            let empty = secantus_core::vars::Vars::new();
            let in_sets = secantus_core::query::InSets::prepare(&sel.filter);
            let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
            let mut kept = Vec::new();
            for d in docs {
                if secantus_core::query::matches(&d, &sel.filter, &empty, None).ok()? {
                    kept.push(d);
                }
            }
            kept
        };
        // An expression key is computed into the scan's target list
        // (`prepare_sort_from_pathkeys`), and the sort compares that column.
        let mut docs = docs;
        for k in &sel.order {
            if let Some(e) = &k.expr {
                for d in &mut docs {
                    let v = secantus_pgplan::sort_key_value(e, d).ok()?;
                    d.insert(k.field.clone(), v);
                }
            }
        }
        let n = docs.len();
        // The rows the Limit fetched from the Sort (`ExecLimit`): its
        // offset and count, or under WITH TIES one more to find the end of
        // the ties, while there are rows; every row with no count.
        let offset = usize::try_from(sel.offset).ok()?;
        let limit = sel.limit.map(usize::try_from).transpose().ok()?;
        let fetched = match limit {
            None => {
                if actual != n.saturating_sub(offset) {
                    return None;
                }
                n
            }
            Some(l) if sel.with_ties => {
                if actual < l.min(n.saturating_sub(offset)) || offset + actual > n {
                    return None;
                }
                (offset + actual + 1).min(n)
            }
            Some(l) => {
                if actual != l.min(n.saturating_sub(offset)) {
                    return None;
                }
                (offset + l).min(n)
            }
        };
        // `ExecSetTupleBound`: a count, not WITH TIES, bounds the sort,
        // which then keeps its tuples in an aset.c context.
        let bound = match limit {
            Some(l) if !sel.with_ties => Some(offset.checked_add(l)?),
            _ => None,
        };
        let ctx = if bound.is_some() {
            TupleContext::AllocSet
        } else {
            TupleContext::Generation
        };
        let tuple = SortTuple::of(sel, &def, false)?;
        let mut spaces = Vec::with_capacity(n);
        for d in &docs {
            let len = tuple.len(d)?;
            spaces.push(if tuple.datum {
                0
            } else {
                chunk_space(len, ctx)
            });
        }
        let work_mem = self.kb_setting("work_mem", 4096);
        let mut cmp = |a: usize, b: usize| compare_rows(&docs[a], &docs[b], &sel.order);
        let run = tuplesort_run(
            &spaces,
            work_mem,
            bound.map(|b| (b, &mut cmp as SortCmp<'_>)),
        )?;
        Some(PlainSortCounts {
            fetched,
            run,
            read,
            kept: n,
        })
    }

    /// A Hash Join of two Seq Scans on one key, its only qual; each scan
    /// bare or with its own Filter (RP-390).
    fn analyze_hash_join(&self, tree: &mut PlanNode, sel: &secantus_pgplan::Select, actual: usize) {
        if let Some(counts) = self.count_hash_join(tree, sel, Some(actual), &[]) {
            apply_hash_counts(tree, &counts);
        }
    }

    /// A Merge Join of two Sorts, each over a Seq Scan (bare or with its
    /// own Filter), on one key, its only qual (RP-1033): each Sort's rows
    /// as the merge read them -- it stops reading a side once the other
    /// runs out, and re-reads a group of inner rows for each outer row
    /// that matches it -- and its quicksort's memory, and each scan's rows.
    fn analyze_merge_join(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) {
        if let Some(c) = self.count_merge_join(tree, sel, actual) {
            let removed = |read: usize, kept: usize, n: &PlanNode| {
                (!n.details.is_empty()).then(|| read - kept)
            };
            for (sort, side) in tree.children.iter_mut().zip(c) {
                sort.actual_rows = Some(side.fetched);
                sort.sort_space = Some(side.space);
                let scan = &mut sort.children[0];
                scan.removed_by_filter = removed(side.read, side.kept, scan);
                scan.actual_rows = Some(side.kept);
            }
        }
    }

    /// [`Self::analyze_merge_join`]'s counts, outer side first; `None`
    /// where any cannot be accounted for exactly.
    fn count_merge_join(
        &self,
        tree: &PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) -> Option<[MergeSideCounts; 2]> {
        if tree.children.len() != 2
            || tree.details.len() != 1
            || tree.details[0].0 != "Merge Cond"
            || tree.details[0].1.contains(" AND ")
        {
            return None;
        }
        let (fill_outer, fill_inner, anti, semi) = match tree.name.as_str() {
            "Merge Join" => (false, false, false, false),
            "Merge Left Join" => (true, false, false, false),
            "Merge Right Join" => (false, true, false, false),
            "Merge Full Join" => (true, true, false, false),
            "Merge Anti Join" => (true, false, true, false),
            "Merge Semi Join" => (false, false, false, true),
            _ => return None,
        };
        let mut scans = Vec::new();
        for sort in &tree.children {
            if sort.name != "Sort" || sort.children.len() != 1 {
                return None;
            }
            scans.push(filtered_seq_scan(&sort.children[0])?);
        }
        let sides = self.merge_join_reads(sel, &scans[0].1, &scans[1].1)?;
        let work_mem = self.kb_setting("work_mem", 4096);
        let mut keys: Vec<Vec<Option<Bson>>> = Vec::new();
        let mut counts = Vec::new();
        for ((sort, (table, alias)), side) in tree.children.iter().zip(&scans).zip(&sides) {
            let (docs, read) = self.scan_rows(sel, &sort.children[0], table, alias)?;
            if docs.is_empty() {
                return None;
            }
            let def = self.defined_table(table)?;
            let mut side_keys = Vec::with_capacity(docs.len());
            let mut lens = Vec::with_capacity(docs.len());
            // One pass-by-value column sorted on itself is a datum sort.
            let datum = side.key_type.is_none()
                && side.read.len() == 1
                && def
                    .columns
                    .iter()
                    .find(|c| c.field() == side.read[0])
                    .is_some_and(|c| heap::type_byval(&c.pg_type));
            for d in &docs {
                let key = merge_key_of(d, &side.key).ok()?;
                if !datum {
                    let computed: Vec<(secantus_pgcatalog::Column, Option<Bson>)> = side
                        .key_type
                        .iter()
                        .map(|t| (secantus_pgcatalog::Column::new("", t, false), key.clone()))
                        .collect();
                    lens.push(heap::minimal_tuple_len_with(
                        &def, d, &side.read, &computed,
                    )?);
                }
                side_keys.push(key);
            }
            let space = tuplesort_space(&lens, docs.len(), work_mem)?;
            // Ascending, NULLs last, as the Sort leaves them for the merge.
            let mut failed = false;
            side_keys.sort_by(|a, b| match (a, b) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(x), Some(y)) => secantus_pgplan::compare_values(x, y).unwrap_or_else(|| {
                    failed = true;
                    std::cmp::Ordering::Equal
                }),
            });
            if failed {
                return None;
            }
            keys.push(side_keys);
            counts.push(MergeSideCounts {
                fetched: 0,
                space,
                read,
                kept: docs.len(),
            });
        }
        // `single_match` (`ExecInitMergeJoin`): an inner-unique join, or a
        // semi join. `skip_mark_restore` (`final_cost_mergejoin`): those,
        // or an anti join, whose merge clause is its only join clause.
        let unique = tree.inner_unique;
        let kind = MergeKind {
            fill_outer,
            fill_inner,
            anti,
            single_match: unique || semi,
            skip_mark_restore: unique || semi || anti,
        };
        let replay = replay_merge_join(&keys[0], &keys[1], kind)?;
        if replay.rows != actual {
            return None;
        }
        counts[0].fetched = replay.outer;
        counts[1].fetched = replay.inner;
        let mut it = counts.into_iter();
        Some([it.next()?, it.next()?])
    }

    /// A Hash Join's children counted, without touching the tree. `top`
    /// is the rows the statement returned when this is the top join; a
    /// lower join (the outer side of a nested loop, RP-390) returns the
    /// rows it joined instead, which the join above runs over; `above` is
    /// that join's filter, which may read the inner side's columns. `None`
    /// where any count cannot be accounted for exactly.
    fn count_hash_join(
        &self,
        tree: &PlanNode,
        sel: &secantus_pgplan::Select,
        top: Option<usize>,
        above: &[&str],
    ) -> Option<HashCounts> {
        // An ON's conjuncts beside its hash clauses are the join's
        // `joinqual`, run on each pair the hash clauses match (RP-390):
        // counted at the top join, whose rows are the statement's.
        let join_filter = match tree.details.as_slice() {
            [(cond, _)] if cond == "Hash Cond" => None,
            [(cond, _), (label, f)] if cond == "Hash Cond" && label == "Join Filter" => {
                top?;
                Some(f.as_str())
            }
            _ => return None,
        };
        if tree.children.len() != 2 {
            return None;
        }
        let hash = &tree.children[1];
        if hash.name != "Hash" || hash.children.len() != 1 {
            return None;
        }
        let (inner_table, inner_alias) = filtered_seq_scan(&hash.children[0])?;
        // A probe side that is no scan is the inner join a LEFT join
        // null-extends (RP-978): the pair counted over its own statement,
        // its rows probing by the column of it the LEFT join's clause reads.
        if filtered_seq_scan(&tree.children[0]).is_none() {
            if join_filter.is_some() {
                return None;
            }
            return self.count_hash_over_pair(tree, sel, top?, (&inner_table, &inner_alias));
        }
        let (outer_table, outer_alias) = filtered_seq_scan(&tree.children[0])?;
        let (outer_key, inner_key, read, (_, _, plan_rows, plan_width)) = match top {
            Some(_) => {
                // A class-constant join this server did not draw as one
                // prints every ON equality (RP-1320).
                if crate::explain::split_conjuncts(&tree.details[0].1).len() != 1 {
                    return None;
                }
                let estimate = hash.children[0].estimate?;
                let (o, i, r) = self.hash_join_reads(sel, &outer_alias, &inner_alias)?;
                (o, i, r, estimate)
            }
            None => {
                let (o, i, r, estimate) = self.lower_hash_reads(
                    sel,
                    &tree.details[0].1,
                    (&outer_table, &outer_alias),
                    (&inner_table, &inner_alias),
                    hash.children[0].details.is_empty(),
                    above,
                )?;
                (
                    crate::scan_estimate::HashKey::field(o),
                    crate::scan_estimate::HashKey::field(i),
                    r,
                    estimate,
                )
            }
        };
        // Each scan's rows: those of its table its Filter keeps
        // (`ExecScan`'s `nfiltered1` counts the rest).
        let (outer_docs, outer_read) =
            self.scan_rows(sel, &tree.children[0], &outer_table, &outer_alias)?;
        let (inner_docs, inner_read) =
            self.scan_rows(sel, &hash.children[0], &inner_table, &inner_alias)?;
        let def = self.defined_table(&inner_table)?;
        // A RIGHT join keeps the inner side's NULL keys in the table
        // (`keepNulls`); the others do not hash them. A FULL join fills
        // both sides (`HJ_FILL_OUTER`, `HJ_FILL_INNER`, RP-1297).
        let full = tree.name == "Hash Full Join";
        let right = tree.name == "Hash Right Join" || full;
        let left = tree.name == "Hash Left Join" || full;
        // An anti join returns each outer row no hashed row matches
        // (RP-1033), a LEFT join's NULL-extended rows.
        let anti = tree.name == "Hash Anti Join";
        if !(right || left || anti || tree.name == "Hash Join") {
            return None;
        }
        // A lower join's rows are built for the join above; a RIGHT
        // one's null-extended rows are not, nor an anti join's.
        if top.is_none() && (right || anti) {
            return None;
        }
        let mut buckets: std::collections::HashMap<Key, Vec<usize>> =
            std::collections::HashMap::new();
        let mut lens = Vec::new();
        let mut inner_nulls = 0usize;
        for (i, d) in inner_docs.iter().enumerate() {
            match hash_key_of(d, &inner_key)? {
                Some(k) => buckets.entry(k).or_default().push(i),
                None if right => inner_nulls += 1,
                None => continue,
            }
            lens.push(heap::minimal_tuple_len(&def, d, &read)?);
        }
        let multiplier = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("hash_mem_multiplier")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(2.0);
        let work_mem = self.kb_setting("work_mem", 4096) * 1024;
        let space_allowed = (work_mem as f64 * multiplier).min(usize::MAX as f64 / 2.0) as usize;
        // `ExecHashJoinImpl`'s HJ_BUILD_HASHTABLE (RP-1771). A join that
        // fills its inner side (RIGHT, FULL) builds the hash first; any
        // other reads the outer side's first row before building it when
        // the join fills its outer side (LEFT, anti) or the outer plan's
        // startup cost is below the Hash's total, and stops on no row --
        // the Hash never executed. An empty hash table (`totalTuples`,
        // the rows with a hashable key) then stops a join that does not
        // fill its outer side: the outer side read its one row, or none.
        let fill_inner = right;
        let fill_outer = left || anti;
        // The plans' costs matter only where a side is empty: a join of
        // an unpriced side with rows on both is counted as before.
        let pre_read = if outer_docs.is_empty() || lens.is_empty() {
            !fill_inner && (fill_outer || tree.children[0].estimate?.0 < hash.estimate?.1)
        } else {
            false
        };
        let outer_empty = pre_read && outer_docs.is_empty();
        let hash_empty = !outer_empty && lens.is_empty() && !fill_outer;
        if outer_empty || hash_empty {
            // A lower join's rows feed the join above, which this does
            // not stop early with it.
            let actual = top?;
            if actual != 0 {
                return None;
            }
            let (n_outer, outer_read, outer_run) = if outer_empty {
                (0, outer_read, true)
            } else if pre_read {
                // The scan returned its first row: the rows its Filter
                // removed before it, in heap order.
                let first = outer_docs.first()?;
                let all = self.table_docs(&outer_table).ok()?;
                let skipped = all.iter().position(|d| d == first)?;
                (1, skipped + 1, true)
            } else {
                (0, 0, false)
            };
            let info = if hash_empty {
                let nbuckets = initial_buckets(plan_rows, plan_width, space_allowed)?;
                Some(build_hash(&[], nbuckets, space_allowed)?)
            } else {
                None
            };
            return Some(HashCounts {
                n_outer,
                outer_read,
                n_inner: if hash_empty { inner_docs.len() } else { 0 },
                inner_read: if hash_empty { inner_read } else { 0 },
                hashed: 0,
                info,
                outer_run,
                joined: 0,
                rows: Vec::new(),
                rels: vec![(outer_table, outer_alias), (inner_table, inner_alias)],
                outer_join: None,
                filter_removed: join_filter.map(|_| 0),
            });
        }
        // A lower join whose side is empty is not counted (the join above
        // reads none of its rows).
        if top.is_none() && (outer_docs.is_empty() || inner_docs.is_empty()) {
            return None;
        }
        // The rows the join returns from these sides, which must be the
        // rows it did return: otherwise a scan read fewer rows than its
        // table holds, and these counts are not the plan's.
        let inner_rows = if top.is_none() || join_filter.is_some() {
            prefixed(&inner_docs, &inner_alias)
        } else {
            Vec::new()
        };
        // The join filter over the two relations' prefixed rows.
        let qual = match join_filter {
            Some(f) => {
                let defs = [
                    self.defined_table(&outer_table)?,
                    self.defined_table(&inner_table)?,
                ];
                let prefixes = [rel_prefix(&outer_alias), rel_prefix(&inner_alias)];
                let relations: Vec<(&str, &str, &TableDef)> = vec![
                    (outer_alias.as_str(), prefixes[0].as_str(), &defs[0]),
                    (inner_alias.as_str(), prefixes[1].as_str(), &defs[1]),
                ];
                Some(secantus_pgplan::plan_relations_expression(f, &relations).ok()?)
            }
            None => None,
        };
        // An anti join leaves an outer row at its first pair the filter
        // keeps, and so does an inner-unique one (`single_match`): which
        // pairs it then evaluates follows the bucket's chain order.
        let single_match = anti || tree.inner_unique;
        let mut rows = Vec::new();
        let mut joined = 0usize;
        let mut filter_removed = 0usize;
        // The hashed rows a pair kept, for a join that fills its inner
        // side (`HeapTupleHeaderSetMatch` runs only where the filter holds).
        let mut matched: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for d in &outer_docs {
            let k = hash_key_of(d, &outer_key)?;
            let hits: &[usize] = k
                .as_ref()
                .and_then(|k| buckets.get(k))
                .map_or(&[], Vec::as_slice);
            let o = if top.is_none() || qual.is_some() {
                Some(prefixed(std::slice::from_ref(d), &outer_alias).pop()?)
            } else {
                None
            };
            // `ExecHashJoinImpl`'s HJ_SCAN_BUCKET: each pair the hash
            // clauses match is run through the `joinqual`; one it rejects
            // is `Rows Removed by Join Filter`.
            let kept: Vec<usize> = match (&qual, &o) {
                (Some(q), Some(o)) => {
                    let mut kept = Vec::with_capacity(hits.len());
                    // `ExecHashTableInsert` pushes each tuple onto its
                    // bucket's head, so a bucket is scanned newest first:
                    // a single-match join stops at the first pair kept in
                    // that order.
                    let order: Box<dyn Iterator<Item = &usize>> = if single_match {
                        Box::new(hits.iter().rev())
                    } else {
                        Box::new(hits.iter())
                    };
                    for &i in order {
                        let mut pair = o.clone();
                        pair.extend(inner_rows[i].clone());
                        match secantus_pgplan::apply_row_expr(q, &pair).ok()? {
                            Bson::Boolean(true) => {
                                kept.push(i);
                                if single_match {
                                    break;
                                }
                            }
                            _ => filter_removed += 1,
                        }
                    }
                    kept
                }
                _ => hits.to_vec(),
            };
            let c = kept.len();
            joined += if anti {
                usize::from(c == 0)
            } else if left {
                c.max(1)
            } else {
                c
            };
            if top.is_none() {
                let o = o?;
                for &i in &kept {
                    let mut pair = o.clone();
                    pair.extend(inner_rows[i].clone());
                    rows.push(pair);
                }
                if left && c == 0 {
                    rows.push(o);
                }
            }
            if right {
                matched.extend(kept);
            }
        }
        if right {
            joined += inner_nulls
                + buckets
                    .values()
                    .flatten()
                    .filter(|i| !matched.contains(*i))
                    .count();
        }
        if top.is_some_and(|actual| joined != actual) {
            return None;
        }
        let nbuckets = initial_buckets(plan_rows, plan_width, space_allowed)?;
        let info = build_hash(&lens, nbuckets, space_allowed)?;
        Some(HashCounts {
            n_outer: outer_docs.len(),
            outer_read,
            n_inner: inner_docs.len(),
            inner_read,
            hashed: lens.len(),
            info: Some(info),
            outer_run: true,
            joined,
            rows,
            rels: vec![(outer_table, outer_alias), (inner_table, inner_alias)],
            outer_join: None,
            filter_removed: join_filter.map(|_| filter_removed),
        })
    }

    /// The top Hash Join of a LEFT join over an inner join nested on its
    /// nullable side (RP-978), the pair its probe side -- the `Hash Right
    /// Join` PostgreSQL draws when hashing the preserved table is
    /// cheaper: the pair's own join counted as a lower join over the
    /// pair's statement (a plain nested loop, or a hash join), its rows
    /// probing the preserved table's hash. `None` where any count cannot
    /// be accounted for exactly.
    fn count_hash_over_pair(
        &self,
        tree: &PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
        (inner_table, inner_alias): (&str, &str),
    ) -> Option<HashCounts> {
        // The pair is the LEFT join's nullable side: probing with it, the
        // join is a RIGHT one, keeping the preserved rows no pair row
        // matched -- and its NULL keys (`keepNulls`).
        if tree.name != "Hash Right Join" {
            return None;
        }
        let pair_sel = crate::nested_join::nested_pair_sel(sel)?;
        let (top_sel, key_alias) = crate::nested_join::nested_top_sel(sel)?;
        let pair_node = &tree.children[0];
        let cond = tree.details[0].1.as_str();
        let mut pair = if pair_node.name.starts_with("Nested Loop")
            && crate::explain::param_scan(pair_node.children.get(1)?)
                .param_cond
                .is_none()
        {
            OuterCounts::Join(Box::new(
                self.count_plain_nest_loop(pair_node, &pair_sel, None)?,
            ))
        } else if pair_node.name == "Hash Join" {
            OuterCounts::Hash(Box::new(self.count_hash_join(
                pair_node,
                &pair_sel,
                None,
                &[cond],
            )?))
        } else {
            return None;
        };
        let (rows, mut rels) = match &mut pair {
            OuterCounts::Join(j) => (std::mem::take(&mut j.rows), j.rels.clone()),
            OuterCounts::Hash(h) => (std::mem::take(&mut h.rows), h.rels.clone()),
            OuterCounts::Scan { .. } => return None,
        };
        let (outer_key, inner_key, read) =
            self.hash_join_reads(&top_sel, &key_alias, inner_alias)?;
        let outer_key = crate::scan_estimate::HashKey {
            field: format!("{}{}", rel_prefix(&key_alias), outer_key.field),
            expr: outer_key.expr,
        };
        let (_, _, plan_rows, plan_width) = tree.children[1].children[0].estimate?;
        let (inner_docs, inner_read) =
            self.scan_rows(sel, &tree.children[1].children[0], inner_table, inner_alias)?;
        // An empty side stops the join before the other is read.
        if rows.is_empty() || inner_docs.is_empty() {
            return None;
        }
        let def = self.defined_table(inner_table)?;
        let mut buckets: std::collections::HashMap<Key, usize> = std::collections::HashMap::new();
        let mut lens = Vec::new();
        let mut inner_nulls = 0usize;
        for d in &inner_docs {
            match hash_key_of(d, &inner_key)? {
                Some(k) => *buckets.entry(k).or_default() += 1,
                None => inner_nulls += 1,
            }
            lens.push(heap::minimal_tuple_len(&def, d, &read)?);
        }
        let mut joined = 0usize;
        let mut matched: std::collections::HashSet<Key> = std::collections::HashSet::new();
        for d in &rows {
            let Some(k) = hash_key_of(d, &outer_key)? else {
                continue;
            };
            if let Some(&c) = buckets.get(&k) {
                joined += c;
                matched.insert(k);
            }
        }
        joined += inner_nulls
            + buckets
                .iter()
                .filter(|(k, _)| !matched.contains(*k))
                .map(|(_, c)| c)
                .sum::<usize>();
        if joined != actual {
            return None;
        }
        let multiplier = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("hash_mem_multiplier")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(2.0);
        let work_mem = self.kb_setting("work_mem", 4096) * 1024;
        let space_allowed = (work_mem as f64 * multiplier).min(usize::MAX as f64 / 2.0) as usize;
        let nbuckets = initial_buckets(plan_rows, plan_width, space_allowed)?;
        let info = build_hash(&lens, nbuckets, space_allowed)?;
        rels.push((inner_table.to_string(), inner_alias.to_string()));
        Some(HashCounts {
            n_outer: rows.len(),
            outer_read: rows.len(),
            n_inner: inner_docs.len(),
            inner_read,
            hashed: lens.len(),
            info: Some(info),
            outer_run: true,
            joined,
            rows: Vec::new(),
            rels,
            outer_join: Some(pair),
            filter_removed: None,
        })
    }

    /// A lower Hash Join's keys, the inner side's fields its Hash node
    /// stores, and its input's estimate, from the plan: its Hash Cond
    /// `(x.c = y.d)`, the inner columns the statement returns or the join
    /// above filters on, and that scan priced as the planner prices it
    /// (the plan above a lower join is not priced, so its node carries no
    /// estimate). A bare inner scan only.
    #[allow(clippy::type_complexity)]
    fn lower_hash_reads(
        &self,
        sel: &secantus_pgplan::Select,
        cond: &str,
        (outer_table, outer_alias): (&str, &str),
        (inner_table, inner_alias): (&str, &str),
        bare_inner: bool,
        above: &[&str],
    ) -> Option<(String, String, Vec<String>, crate::scan_estimate::Estimate)> {
        if !bare_inner {
            return None;
        }
        let body = cond.strip_prefix('(')?.strip_suffix(')')?;
        let (l, r) = body.split_once(" = ")?;
        let (la, lc) = l.split_once('.')?;
        let (ra, rc) = r.split_once('.')?;
        let (outer_col, inner_col) = if la == outer_alias && ra == inner_alias {
            (lc, rc)
        } else if ra == outer_alias && la == inner_alias {
            (rc, lc)
        } else {
            return None;
        };
        let outer_def = self.defined_table(outer_table)?;
        let inner_def = self.defined_table(inner_table)?;
        let outer_key = outer_def.field_of(outer_col)?;
        let inner_key = inner_def.field_of(inner_col)?;
        let sep = secantus_pgplan::joins::SEP;
        let mut read = Vec::new();
        for c in &inner_def.columns {
            let returned = sel.columns.iter().any(|(_, f)| {
                f.split_once(sep)
                    .is_some_and(|(a, col)| a == inner_alias && col == c.name)
            });
            let named = format!("{inner_alias}.{}", c.name);
            let filtered = above.iter().any(|q| {
                q.match_indices(&named).any(|(i, _)| {
                    let before = q[..i].chars().next_back();
                    let after = q[i + named.len()..].chars().next();
                    let word =
                        |ch: Option<char>| ch.is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
                    !word(before) && !word(after)
                })
            });
            if returned || filtered {
                read.push(inner_def.field_of(&c.name)?);
            }
        }
        if !read.contains(&inner_key) {
            read.push(inner_key.clone());
        }
        let estimate = self.bare_hash_input_estimate(inner_table, &inner_key, &read)?;
        Some((outer_key, inner_key, read, estimate))
    }

    /// A Nested Loop over a Seq Scan (bare or with its own Filter, RP-390)
    /// whose inner side is an index scan parameterized by the outer row,
    /// its Index Cond the inner side's only qual (RP-354's plan).
    fn analyze_param_nest_loop(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) {
        if !tree.details.is_empty() {
            return;
        }
        // An anti join returns each outer row its probe finds nothing for,
        // and leaves a probe at its first match (`ExecNestLoop`, RP-1295).
        let anti = tree.name == "Nested Loop Anti Join";
        let left = match tree.name.as_str() {
            "Nested Loop" | "Nested Loop Anti Join" => false,
            "Nested Loop Left Join" => true,
            _ => return,
        };
        // The outer side: a filtered Seq Scan, or (RP-390) a chain of
        // plain Nested Loops, whose joined rows drive the inner scan.
        let chain = if filtered_seq_scan(&tree.children[0]).is_some() {
            None
        } else if tree.children[0].name.starts_with("Nested Loop")
            && tree.children[0]
                .children
                .get(1)
                .is_some_and(|n| crate::explain::param_scan(n).param_cond.is_none())
        {
            match self.count_plain_nest_loop(&tree.children[0], sel, None) {
                Some(c) => Some(c),
                None => return,
            }
        } else {
            return;
        };
        let memoized = tree.children[1].name == "Memoize";
        let inner = crate::explain::param_scan(&tree.children[1]);
        let index_only = inner.name.starts_with("Index Only Scan using ");
        if !(index_only || inner.name.starts_with("Index Scan using ")) {
            return;
        }
        let Some((inner_table, _)) = leaf_relation(inner) else {
            return;
        };
        let [(label, cond)] = inner.details.as_slice() else {
            return;
        };
        if label != "Index Cond" {
            return;
        }
        // Each conjunct `(column op alias.column)`, as `move_param_conds`
        // writes it, all over the one index column: two bounds are one
        // Index Cond of both.
        let mut quals: Vec<(&str, &str, i64)> = Vec::new();
        let mut col = None;
        let mut param_alias: Option<&str> = None;
        let conjuncts = crate::explain::split_conjuncts(cond);
        for c in &conjuncts {
            let Some(body) = c.strip_prefix('(').and_then(|c| c.strip_suffix(')')) else {
                return;
            };
            let mut parts = body.splitn(3, ' ');
            let (Some(own), Some(op), Some(other)) = (parts.next(), parts.next(), parts.next())
            else {
                return;
            };
            // The outer side: `alias.column`, or (RP-914) that column plus
            // or minus an integer constant, `(e.a + 1)`.
            let Some((other, offset)) = outer_operand(other) else {
                return;
            };
            let Some((alias, outer_col)) = other.split_once('.') else {
                return;
            };
            if param_alias.is_some_and(|a| a != alias)
                || !["=", "<", "<=", ">", ">="].contains(&op)
                || col.is_some_and(|c| c != own)
            {
                return;
            }
            col = Some(own);
            param_alias = Some(alias);
            quals.push((op, outer_col, offset));
        }
        let (Some(col), Some(param_alias)) = (col, param_alias) else {
            return;
        };
        // An inner side unique on its equality to the outer row (RP-978)
        // finds at most one row a loop, which the scan below counts as
        // PostgreSQL's executor returns it; any other unique inner is not
        // modelled.
        if tree.inner_unique && !quals.iter().any(|(op, _, _)| *op == "=") {
            return;
        }
        // The relation the parameters come from.
        let (outer_table, outer_alias) = match &chain {
            None => match filtered_seq_scan(&tree.children[0]) {
                Some(r) => r,
                None => return,
            },
            Some(c) => match c.rels.iter().find(|(_, a)| a == param_alias) {
                Some(r) => r.clone(),
                None => return,
            },
        };
        if outer_alias != param_alias {
            return;
        }
        let holds = |op: &str, inner: f64, outer: f64| match op {
            "=" => inner == outer,
            "<" => inner < outer,
            "<=" => inner <= outer,
            ">" => inner > outer,
            ">=" => inner >= outer,
            _ => false,
        };
        let (Some(outer_def), Some(inner_def)) = (
            self.defined_table(&outer_table),
            self.defined_table(&inner_table),
        ) else {
            return;
        };
        let Some(inner_field) = inner_def.field_of(col) else {
            return;
        };
        let Some(outer_fields) = quals
            .iter()
            .map(|(op, c, o)| Some((*op, outer_def.field_of(c)?, *o)))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        if !self.has_heap(&inner_table)
            || self
                .with_heap_read(&inner_table, |h| h.has_dead_entries())
                .unwrap_or(true)
        {
            return;
        }
        // The outer rows: those the scan's Filter keeps, or each row the
        // chain joined, as the parameter relation's own fields.
        let (outer_docs, outer_read) = match &chain {
            None => match self.scan_rows(sel, &tree.children[0], &outer_table, &outer_alias) {
                Some(r) => r,
                None => return,
            },
            Some(c) => {
                let prefix = rel_prefix(&outer_alias);
                let docs: Vec<Document> = c
                    .rows
                    .iter()
                    .map(|d| {
                        d.iter()
                            .filter_map(|(k, v)| {
                                k.strip_prefix(&prefix).map(|k| (k.to_string(), v.clone()))
                            })
                            .collect()
                    })
                    .collect();
                let n = docs.len();
                (docs, n)
            }
        };
        let Ok(inner_docs) = self.table_docs(&inner_table) else {
            return;
        };
        // An empty outer side runs the inner scan no times: it prints
        // `(never executed)` (RP-2106).
        // Each inner row's key and whether its heap page is all-visible.
        let mut keyed: Vec<(f64, i64)> = Vec::new();
        let mut keyed_docs: Vec<&Document> = Vec::new();
        for d in &inner_docs {
            match d.get(&inner_field) {
                None | Some(Bson::Null) => continue,
                v => match (number(v), heap::ctid_of(d)) {
                    (Some(n), Some(c)) => {
                        keyed.push((n, c));
                        keyed_docs.push(d);
                    }
                    _ => return,
                },
            }
        }
        // A B-tree holds equal keys in their rows' heap order, so the one
        // match an anti join reads is its earliest row. Nothing is cached
        // for an anti join, so `keyed_docs` need not follow.
        if anti {
            if memoized {
                return;
            }
            keyed.sort_by_key(|(_, c)| *c);
        }
        let Ok(visible) = self.with_heap_read(&inner_table, |h| {
            keyed
                .iter()
                .map(|(_, c)| h.all_visible(*c))
                .collect::<Vec<bool>>()
        }) else {
            return;
        };
        // A Memoize's cache (RP-916): each distinct parameter set the
        // outer rows bring, in their order, is one miss -- the scan run
        // once for it -- and every repeat a hit, while the cache holds every
        // entry (`cache_lookup`). Its memory is each entry's
        // `EMPTY_ENTRY_MEMORY_BYTES` -- a MemoizeEntry and a MemoizeKey (24
        // bytes each) and the parameters' minimal tuple -- and each row's
        // `CACHE_TUPLE_BYTES`, a MemoizeTuple (16) and its minimal tuple.
        let memo_read = memoized
            .then(|| tree.children[1].memo.as_ref().map(|m| m.read.clone()))
            .flatten();
        if memoized && memo_read.is_none() {
            return;
        }
        // Its key must be the Index Cond's outer columns, one each: a
        // clause the scan dropped as implied still keys it (`r.a < k.a and
        // r.a <> k.a` is keyed `r.a, r.a`), which is not counted here.
        if memoized {
            let written: Vec<String> = quals
                .iter()
                .map(|(_, c, o)| match o {
                    0 => format!("{outer_alias}.{c}"),
                    o if *o > 0 => format!("({outer_alias}.{c} + {o})"),
                    o => format!("({outer_alias}.{c} - {})", -o),
                })
                .collect();
            let key = tree.children[1]
                .details
                .iter()
                .find(|(k, _)| k == "Cache Key")
                .map(|(_, v)| v.clone());
            if key.as_deref() != Some(written.join(", ").as_str()) {
                return;
            }
        }
        let param_fields: Vec<String> = outer_fields.iter().map(|(_, f, _)| f.clone()).collect();
        let row_lens: Vec<usize> = match &memo_read {
            Some(read) => {
                let Some(lens) = keyed_docs
                    .iter()
                    .map(|d| heap::minimal_tuple_len(&inner_def, d, read))
                    .collect::<Option<Vec<usize>>>()
                else {
                    return;
                };
                lens
            }
            None => Vec::new(),
        };
        let mut seen: std::collections::HashSet<Vec<Option<Key>>> =
            std::collections::HashSet::new();
        let (mut misses, mut miss_rows, mut memory) = (0usize, 0usize, 0usize);
        let mut total = 0usize;
        let mut fetches = 0usize;
        let mut joined = 0usize;
        for d in &outer_docs {
            // The cache key's values; a NULL one is a key like any other.
            let mut cache_key = Vec::with_capacity(outer_fields.len());
            let mut params = Vec::with_capacity(outer_fields.len());
            let mut null = false;
            for (op, f, offset) in &outer_fields {
                let Some(k) = key_of(d.get(f)) else {
                    return;
                };
                cache_key.push(k);
                match d.get(f) {
                    // A NULL parameter makes the index scan return nothing.
                    None | Some(Bson::Null) => null = true,
                    v => match number(v) {
                        Some(n) => params.push((*op, n + *offset as f64)),
                        None => return,
                    },
                }
            }
            let miss = !memoized || seen.insert(cache_key);
            let mut here = 0usize;
            if !null {
                for (i, ((k, _), vis)) in keyed.iter().zip(&visible).enumerate() {
                    if params.iter().all(|(op, v)| holds(op, *k, *v)) {
                        here += 1;
                        if miss {
                            fetches += usize::from(!vis);
                            if memoized {
                                memory += 16 + row_lens[i];
                            }
                        }
                        if anti {
                            break;
                        }
                    }
                }
            }
            if memoized && miss {
                let Some(key_len) = heap::minimal_tuple_len(&outer_def, d, &param_fields) else {
                    return;
                };
                memory += 24 + 24 + key_len;
                misses += 1;
                miss_rows += here;
            }
            total += here;
            joined += if anti {
                usize::from(here == 0)
            } else if left {
                here.max(1)
            } else {
                here
            };
        }
        if joined != actual {
            return;
        }
        // A cache past `hash_mem` evicts (`cache_reduce_memory`), which is
        // not modelled.
        let multiplier = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("hash_mem_multiplier")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(2.0);
        let hash_mem = self.kb_setting("work_mem", 4096) as f64 * 1024.0 * multiplier;
        if memoized && memory as f64 > hash_mem {
            return;
        }
        let loops = outer_docs.len();
        let outer = &mut tree.children[0];
        if let Some(c) = &chain {
            apply_nest_counts(outer, c);
        } else if !outer.details.is_empty() {
            outer.removed_by_filter = Some(outer_read - loops);
        }
        outer.actual_rows = Some(loops);
        let inner = &mut tree.children[1];
        inner.actual_rows = Some(per_loop(total, loops));
        inner.actual_loops = Some(loops);
        let inner = if memoized {
            // A Memoize never run prints no cache line
            // (`show_memoize_info`'s `cache_misses > 0`).
            if let Some(m) = inner.memo.as_mut().filter(|_| loops > 0) {
                m.stats = Some(crate::explain::MemoStats {
                    hits: loops - misses,
                    misses,
                    evictions: 0,
                    overflows: 0,
                    peak_bytes: memory,
                });
            }
            let scan = &mut inner.children[0];
            scan.actual_rows = Some(per_loop(miss_rows, misses));
            scan.actual_loops = Some(misses);
            scan
        } else {
            inner
        };
        // Its Index Cond is its only qual: nothing rechecked or filtered,
        // which the structured formats print as a zero.
        if index_only {
            inner.heap_fetches = Some(fetches);
        } else {
            inner.removed_by_filter = Some(0);
        }
    }

    /// The rows a join's Seq Scan of `table` returns, and the rows it
    /// read: its table's, less those its Filter rejects. `None` where the
    /// scan's filter cannot be found, or a row cannot be matched.
    fn scan_rows(
        &self,
        sel: &secantus_pgplan::Select,
        scan: &PlanNode,
        table: &str,
        alias: &str,
    ) -> Option<(Vec<Document>, usize)> {
        if scan.details.is_empty() {
            let docs = self.table_docs(table).ok()?;
            let read = docs.len();
            return Some((docs, read));
        }
        self.leaf_scan_rows(sel, table, alias)
    }

    /// The rows the filtered scan of `alias` (of `table`) in the join of
    /// `sel` returns: its own predicates and the WHERE's pushed to it,
    /// with the rows it read. `None` where no predicate of it is found.
    fn leaf_scan_rows(
        &self,
        sel: &secantus_pgplan::Select,
        table: &str,
        alias: &str,
    ) -> Option<(Vec<Document>, usize)> {
        let docs = self.table_docs(table).ok()?;
        let read = docs.len();
        let filter = match self.class_scan_filter(sel, alias) {
            Some(filter) => filter,
            None if sel.join.is_some() => return self.narrow_scan_rows(sel, docs, alias),
            None => self.join_leaf_scan_filter(sel, alias)?,
        };
        // A Filter the plan prints must be a filter this found.
        if filter.is_empty() {
            return None;
        }
        let empty = secantus_core::vars::Vars::new();
        let in_sets = secantus_core::query::InSets::prepare(&filter);
        let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
        let mut kept = Vec::new();
        for d in docs {
            if secantus_core::query::matches(&d, &filter, &empty, None).ok()? {
                kept.push(d);
            }
        }
        Some((kept, read))
    }

    /// The rows a narrow-path join's filtered Seq Scan of `alias` returns
    /// (RP-1349): its table's rows the WHERE predicates naming it keep,
    /// with the constants its equivalence class carries across the ON
    /// (`narrow_with_implied`, as the plan prints them), tested by the
    /// executor's own predicates (`narrow_join_preds`). `None` for a
    /// subquery side, a WHERE the narrow join does not hold whole, or a
    /// scan with no predicate of its own, whose printed Filter this
    /// cannot have found.
    fn narrow_scan_rows(
        &self,
        sel: &secantus_pgplan::Select,
        docs: Vec<Document>,
        alias: &str,
    ) -> Option<(Vec<Document>, usize)> {
        let j = sel.join.as_deref()?;
        if j.left_sub.is_some()
            || j.right_sub.is_some()
            || !sel.filter.is_empty()
            || sel.residual.is_some()
        {
            return None;
        }
        let (implied, _) = self.narrow_with_implied(j)?;
        let left = if implied.left.1 == alias {
            true
        } else if implied.right.1 == alias {
            false
        } else {
            return None;
        };
        if !implied.filter.iter().any(|p| p.alias == alias) {
            return None;
        }
        let (lpreds, rpreds) = self.narrow_join_preds(&implied).ok()?;
        let preds = if left { lpreds } else { rpreds };
        let read = docs.len();
        let kept = docs
            .into_iter()
            .filter(|d| preds.iter().all(|keep| keep(d)))
            .collect();
        Some((kept, read))
    }

    /// A Nested Loop with no qual over a Seq Scan, its inner side a
    /// Materialize of a join (an inner join nested in an outer one,
    /// RP-978). With no qual every outer row pairs with each row the join
    /// returned -- a LEFT join's outer row that finds none is
    /// null-extended once -- so the join returned the loop's rows over the
    /// outer rows, which its own counts are checked against. The
    /// Materialize runs the join once and returns its rows on every loop.
    /// A LEFT join returning just its outer rows could be over a join of
    /// one row or of none: not counted.
    fn analyze_nest_over_join(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) {
        if !tree.details.is_empty() || tree.children.len() != 2 {
            return;
        }
        let left = match tree.name.as_str() {
            "Nested Loop" => false,
            "Nested Loop Left Join" => true,
            _ => return,
        };
        let Some((table, alias)) = filtered_seq_scan(&tree.children[0]) else {
            return;
        };
        let Some((docs, read)) = self.scan_rows(sel, &tree.children[0], &table, &alias) else {
            return;
        };
        let n_outer = docs.len();
        if n_outer == 0 || !actual.is_multiple_of(n_outer) {
            return;
        }
        let joined = actual / n_outer;
        if left && joined <= 1 {
            return;
        }
        let Some(pair) = crate::nested_join::nested_pair_sel(sel) else {
            return;
        };
        let mut join = tree.children[1].children[0].clone();
        self.analyze_join_children(&mut join, &pair, joined);
        if join.children.iter().any(|c| c.actual_rows.is_none()) {
            return;
        }
        join.actual_rows = Some(joined);
        let outer = &mut tree.children[0];
        if !outer.details.is_empty() {
            outer.removed_by_filter = Some(read - n_outer);
        }
        outer.actual_rows = Some(n_outer);
        let material = &mut tree.children[1];
        material.actual_rows = Some(joined);
        material.actual_loops = Some(n_outer);
        material.children[0] = join;
    }

    /// A Nested Loop with no qual over a Seq Scan into a Hash Join that
    /// probes with a bare Seq Scan and hashes an index scan parameterized
    /// by the outer row: the plan of a LEFT join into the inner join it
    /// null-extends (RP-978), the pair joined to its key table probed by
    /// the preserved row (`s left join (e join k on k.a = e.a) on s.a =
    /// k.a`). Each outer row rescans the Hash Join, and a parameter that
    /// changed under its Hash rebuilds the table (`ExecReScanHashJoin`),
    /// so every loop runs the index scan once for that row's key. Before
    /// building, `ExecHashJoinImpl` fetches the first probe row where that
    /// side is cheaper to start than the Hash is to finish -- until a
    /// probe row has been seen (`hj_OuterNotEmpty`, which a rebuilding
    /// rescan keeps) -- and an empty table ends the loop with no probe
    /// row read past that one. The Hash's instrumentation is the largest
    /// of each loop's table (`ExecHashAccumInstrumentation`).
    fn analyze_nest_into_param_hash(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) {
        self.count_nest_into_param_hash(tree, sel, actual);
    }

    /// [`Self::analyze_nest_into_param_hash`]'s counts, printed onto
    /// `tree`; `None`, the tree untouched, where any count cannot be
    /// accounted for exactly.
    fn count_nest_into_param_hash(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) -> Option<()> {
        if !tree.details.is_empty() || tree.inner_unique || tree.children.len() != 2 {
            return None;
        }
        let left = match tree.name.as_str() {
            "Nested Loop" => false,
            "Nested Loop Left Join" => true,
            _ => return None,
        };
        let (outer_table, outer_alias) = filtered_seq_scan(&tree.children[0])?;
        let join = &tree.children[1];
        let [(label, hash_cond)] = join.details.as_slice() else {
            return None;
        };
        if label != "Hash Cond" || join.children.len() != 2 {
            return None;
        }
        let (probe_table, probe_alias) = bare_seq_scan(&join.children[0])?;
        let hash = &join.children[1];
        let [scan] = hash.children.as_slice() else {
            return None;
        };
        if hash.name != "Hash" || !scan.name.starts_with("Index Scan using ") {
            return None;
        }
        let (key_table, key_alias) = leaf_relation(scan)?;
        let [(label, index_cond)] = scan.details.as_slice() else {
            return None;
        };
        if label != "Index Cond" {
            return None;
        }
        // The Index Cond `(column = outer.column)`, as `move_param_conds`
        // writes it.
        let plain = |s: &str| !s.is_empty() && !s.contains([' ', '(', ')']);
        let (own, param) = index_cond
            .strip_prefix('(')?
            .strip_suffix(')')?
            .split_once(" = ")?;
        let (param_alias, param_col) = param.split_once('.')?;
        if !plain(own) || !plain(param_col) || param_alias != outer_alias {
            return None;
        }
        // The Hash Cond `(probe.column = key.column)`, either way round.
        let (l, r) = hash_cond
            .strip_prefix('(')?
            .strip_suffix(')')?
            .split_once(" = ")?;
        let (la, lc) = l.split_once('.')?;
        let (ra, rc) = r.split_once('.')?;
        let (probe_col, key_col) = if la == probe_alias && ra == key_alias {
            (lc, rc)
        } else if ra == probe_alias && la == key_alias {
            (rc, lc)
        } else {
            return None;
        };
        if ![lc, rc].iter().all(|c| plain(c)) {
            return None;
        }
        let outer_def = self.defined_table(&outer_table)?;
        let probe_def = self.defined_table(&probe_table)?;
        let key_def = self.defined_table(&key_table)?;
        let param_field = outer_def.field_of(param_col)?;
        let index_field = key_def.field_of(own)?;
        let probe_key = crate::scan_estimate::HashKey::field(probe_def.field_of(probe_col)?);
        let key_key = crate::scan_estimate::HashKey::field(key_def.field_of(key_col)?);
        // The fields the index scan projects into the Hash: the key
        // table's columns the statement returns, and its hash key.
        let sep = secantus_pgplan::joins::SEP;
        let mut read = Vec::new();
        for c in &key_def.columns {
            let returned = sel.columns.iter().any(|(_, f)| {
                f.split_once(sep)
                    .is_some_and(|(a, col)| a == key_alias && col == c.name)
            });
            if returned {
                read.push(key_def.field_of(&c.name)?);
            }
        }
        if !read.contains(&key_key.field) {
            read.push(key_key.field.clone());
        }
        let (probe_startup, _, _, _) = join.children[0].estimate?;
        let (_, hash_total, _, _) = hash.estimate?;
        let (_, _, plan_rows, plan_width) = scan.estimate?;
        // The probe row fetched before the build (`ExecHashJoinImpl`).
        let fetch_first = probe_startup < hash_total;

        let (outer_docs, outer_read) =
            self.scan_rows(sel, &tree.children[0], &outer_table, &outer_alias)?;
        if outer_docs.is_empty() {
            return None;
        }
        let probe_docs = self.table_docs(&probe_table).ok()?;
        let n_probe = probe_docs.len();
        let mut probe_keys: std::collections::HashMap<Key, usize> =
            std::collections::HashMap::new();
        for d in &probe_docs {
            if let Some(k) = hash_key_of(d, &probe_key)? {
                *probe_keys.entry(k).or_default() += 1;
            }
        }
        let key_docs = self.table_docs(&key_table).ok()?;
        let mut by_param: std::collections::HashMap<Key, Vec<usize>> =
            std::collections::HashMap::new();
        for (i, d) in key_docs.iter().enumerate() {
            if let Some(k) = key_of(d.get(&index_field))? {
                by_param.entry(k).or_default().push(i);
            }
        }
        let multiplier = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("hash_mem_multiplier")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(2.0);
        let work_mem = self.kb_setting("work_mem", 4096) * 1024;
        let space_allowed = (work_mem as f64 * multiplier).min(usize::MAX as f64 / 2.0) as usize;
        let nbuckets = initial_buckets(plan_rows, plan_width, space_allowed)?;

        let mut outer_not_empty = false;
        let (mut probe_loops, mut probe_rows) = (0usize, 0usize);
        let (mut builds, mut hashed, mut fetched) = (0usize, 0usize, 0usize);
        let mut info: Option<HashInfo> = None;
        let (mut join_rows, mut joined) = (0usize, 0usize);
        for d in &outer_docs {
            let mut first = false;
            if fetch_first && !outer_not_empty {
                probe_loops += 1;
                if n_probe == 0 {
                    // No probe row: the join ends before its Hash runs.
                    joined += usize::from(left);
                    continue;
                }
                first = true;
                outer_not_empty = true;
            }
            builds += 1;
            // A NULL parameter makes the index scan return nothing.
            let matches = match key_of(d.get(&param_field))? {
                Some(k) => by_param.get(&k).map_or(&[][..], Vec::as_slice),
                None => &[],
            };
            fetched += matches.len();
            let mut keys: std::collections::HashMap<Key, usize> = std::collections::HashMap::new();
            let mut lens = Vec::new();
            for &i in matches {
                // A NULL key is not hashed (an inner join's `keepNulls`).
                if let Some(k) = hash_key_of(&key_docs[i], &key_key)? {
                    *keys.entry(k).or_default() += 1;
                    lens.push(heap::minimal_tuple_len(&key_def, &key_docs[i], &read)?);
                }
            }
            hashed += lens.len();
            let built = build_hash(&lens, nbuckets, space_allowed)?;
            info = Some(match info {
                None => built,
                Some(i) => HashInfo {
                    buckets: i.buckets.max(built.buckets),
                    original_buckets: i.original_buckets.max(built.original_buckets),
                    batches: i.batches.max(built.batches),
                    original_batches: i.original_batches.max(built.original_batches),
                    peak_bytes: i.peak_bytes.max(built.peak_bytes),
                },
            });
            let here = if lens.is_empty() {
                // An empty table ends the join: only the row fetched
                // first was read.
                probe_rows += usize::from(first);
                0
            } else {
                probe_loops += usize::from(!first);
                probe_rows += n_probe;
                keys.iter()
                    .map(|(k, c)| c * probe_keys.get(k).copied().unwrap_or(0))
                    .sum()
            };
            join_rows += here;
            joined += if left { here.max(1) } else { here };
        }
        if joined != actual {
            return None;
        }
        let loops = outer_docs.len();
        {
            let outer = &mut tree.children[0];
            if !outer.details.is_empty() {
                outer.removed_by_filter = Some(outer_read - loops);
            }
            outer.actual_rows = Some(loops);
            let join = &mut tree.children[1];
            join.actual_rows = Some(per_loop(join_rows, loops));
            join.actual_loops = Some(loops);
            let probe = &mut join.children[0];
            probe.actual_rows = Some(per_loop(probe_rows, probe_loops));
            probe.actual_loops = Some(probe_loops);
            let hash = &mut join.children[1];
            hash.actual_rows = Some(per_loop(hashed, builds));
            hash.actual_loops = Some(builds);
            hash.hash_info = info;
            let scan = &mut hash.children[0];
            scan.actual_rows = Some(per_loop(fetched, builds));
            scan.actual_loops = Some(builds);
            // Its Index Cond is its only qual: nothing rechecked, which
            // the structured formats print as a zero.
            scan.removed_by_filter = Some(0);
        }
        Some(())
    }

    /// A plain Nested Loop's children counted, without touching the
    /// tree: its outer side a filtered Seq Scan or (a chain of three or
    /// more relations, RP-390) another plain Nested Loop, its inner side a
    /// filtered Seq Scan, under a Materialize or rescanned bare. `top` is
    /// the rows the statement returned when this is the top join; a lower
    /// join's rows are what its own pairs produce. `None` where any count
    /// cannot be accounted for exactly.
    fn count_plain_nest_loop(
        &self,
        tree: &PlanNode,
        sel: &secantus_pgplan::Select,
        top: Option<usize>,
    ) -> Option<NestCounts> {
        if tree.inner_unique || tree.children.len() != 2 {
            return None;
        }
        let cond = match tree.details.as_slice() {
            [] => None,
            [(label, c)] if label == "Join Filter" => Some(c.clone()),
            _ => return None,
        };
        let left = match tree.name.as_str() {
            "Nested Loop" => false,
            "Nested Loop Left Join" => true,
            _ => return None,
        };
        let outer_node = &tree.children[0];
        let outer = if let Some((table, alias)) = filtered_seq_scan(outer_node) {
            let (docs, read) = self.scan_rows(sel, outer_node, &table, &alias)?;
            OuterCounts::Scan {
                rows: prefixed(&docs, &alias),
                read,
                rels: vec![(table, alias)],
            }
        } else if outer_node.name.starts_with("Nested Loop")
            && crate::explain::param_scan(outer_node.children.get(1)?)
                .param_cond
                .is_none()
        {
            OuterCounts::Join(Box::new(self.count_plain_nest_loop(outer_node, sel, None)?))
        } else if outer_node.name.starts_with("Hash") && outer_node.name.ends_with(" Join") {
            let above: Vec<&str> = cond.iter().map(String::as_str).collect();
            OuterCounts::Hash(Box::new(
                self.count_hash_join(outer_node, sel, None, &above)?,
            ))
        } else {
            return None;
        };
        let inner = &tree.children[1];
        let material = inner.name == "Materialize";
        let scan = if material {
            match inner.children.as_slice() {
                [only] => only,
                _ => return None,
            }
        } else {
            inner
        };
        let (inner_table, inner_alias) = filtered_seq_scan(scan)?;
        let (inner_docs, inner_read) = self.scan_rows(sel, scan, &inner_table, &inner_alias)?;
        let (outer_rows, mut rels) = match &outer {
            OuterCounts::Scan { rows, rels, .. } => (rows, rels.clone()),
            OuterCounts::Join(j) => (&j.rows, j.rels.clone()),
            OuterCounts::Hash(h) => (&h.rows, h.rels.clone()),
        };
        rels.push((inner_table, inner_alias.clone()));
        let (n_outer, n_inner) = (outer_rows.len(), inner_docs.len());
        let pairs = n_outer.checked_mul(n_inner)?;
        let chain = !matches!(outer, OuterCounts::Scan { .. });
        if top.is_some() && (n_outer == 0 || n_inner == 0) {
            return None;
        }
        // Each pair evaluated: a chain's lower rows, and a LEFT join's
        // null-extended ones, need it; a plain two-table inner join's
        // kept pairs are the rows the statement returned.
        let evaluate = chain || left || top.is_none();
        if evaluate && pairs > MAX_COUNTED_PAIRS {
            return None;
        }
        let inner_rows = prefixed(&inner_docs, &inner_alias);
        let (kept, rows) = match (&cond, evaluate) {
            (None, _) => {
                // With no filter every outer row pairs with every inner row
                // (the inner side is not empty), so a LEFT join null-extends
                // none and returns the pairs, as an inner one does (RP-396).
                let rows = if top.is_none() {
                    cross(outer_rows, &inner_rows, |_| Some(true), left)?.1
                } else {
                    Vec::new()
                };
                (pairs, rows)
            }
            (Some(c), true) => {
                let mut defs = Vec::new();
                for (table, _) in &rels {
                    defs.push(self.defined_table(table)?);
                }
                let prefixes: Vec<String> = rels.iter().map(|(_, a)| rel_prefix(a)).collect();
                let relations: Vec<(&str, &str, &TableDef)> = rels
                    .iter()
                    .zip(&prefixes)
                    .zip(&defs)
                    .map(|(((_, a), p), d)| (a.as_str(), p.as_str(), d))
                    .collect();
                let qual = secantus_pgplan::plan_relations_expression(c, &relations).ok()?;
                cross(
                    outer_rows,
                    &inner_rows,
                    |pair| {
                        secantus_pgplan::apply_row_expr(&qual, pair)
                            .ok()
                            .map(|v| matches!(v, Bson::Boolean(true)))
                    },
                    left,
                )?
            }
            (Some(_), false) => {
                let actual = top?;
                if actual > pairs {
                    return None;
                }
                (actual, Vec::new())
            }
        };
        // A LEFT join with a filter adds a null-extended row for each
        // outer row that kept no pair.
        let joined = if left && cond.is_some() {
            rows.len()
        } else {
            kept
        };
        if let Some(actual) = top {
            if joined != actual {
                return None;
            }
        }
        Some(NestCounts {
            outer,
            n_inner,
            inner_read,
            material,
            kept,
            pairs,
            filtered: cond.is_some(),
            joined,
            rows,
            rels,
        })
    }

    /// A Nested Loop of plain Seq Scans or of a chain of them, the inner
    /// one under a Materialize or rescanned bare, its qual (if any) a Join
    /// Filter.
    fn analyze_plain_nest_loop(
        &self,
        tree: &mut PlanNode,
        sel: &secantus_pgplan::Select,
        actual: usize,
    ) {
        if let Some(counts) = self.count_plain_nest_loop(tree, sel, Some(actual)) {
            apply_nest_counts(tree, &counts);
        }
    }

    /// The Nested Loop of a join whose key a WHERE constant's class fixes
    /// (RP-1303), at the top of the plan or under its Sort or Aggregate,
    /// run over its two scans: each Seq Scan's, index scan's or bitmap
    /// scan's own counts under its filter, the class's constant in it.
    /// Counted before the statement runs, as a lone scan's index tuples
    /// are (RP-384). Under a bare Limit (RP-1571) the loop runs until the
    /// Limit has its rows past its offset: `ExecLimit` asks for no row
    /// after those, so each scan stops where that row was read. `None`
    /// for any other plan, and where any count cannot be accounted for
    /// exactly.
    pub(crate) fn count_class_loop(
        &self,
        tree: &PlanNode,
        stmt: &secantus_pgplan::Statement,
    ) -> Option<ClassLoopCounts> {
        use secantus_pgplan::Statement;
        let node = class_loop(tree)?;
        // The rows the Limit takes from the join, and its offset.
        let mut limited = None;
        let mut offset = 0usize;
        let scans = match stmt {
            Statement::Select(sel) if tree.name == "Limit" => {
                if !sel.order.is_empty() || sel.with_ties {
                    return None;
                }
                offset = usize::try_from(sel.offset).ok()?;
                // A LIMIT 0 reads nothing (`LIMIT_EMPTY`), whatever its
                // offset.
                limited = match sel.limit {
                    Some(0) => Some(0),
                    Some(n) => Some(offset.checked_add(usize::try_from(n).ok()?)?),
                    None => None,
                };
                let mut cleared = sel.clone();
                cleared.limit = None;
                cleared.offset = 0;
                self.class_join_scans(&cleared)?
            }
            Statement::Select(sel) => {
                let cleared = if tree.name == "Sort" {
                    // Ordered by the keys no WHERE constant fixes (RP-1348).
                    let reduced = self.joined_reduced_order_select(sel).map(|(s, _)| s);
                    let sel = reduced.as_ref().unwrap_or(sel);
                    self.joined_sort_select(sel)
                        .or_else(|| self.class_join_order(sel, None).map(|o| o.select))
                } else {
                    self.joined_redundant_order_select(sel)
                };
                self.class_join_scans(cleared.as_ref().unwrap_or(sel))?
            }
            Statement::Aggregate(agg) => {
                self.class_join_scans(&Self::aggregate_join_select(agg)?)?
            }
            _ => return None,
        };
        let cond = match node
            .details
            .iter()
            .filter(|(k, _)| k != "Output")
            .collect::<Vec<_>>()
            .as_slice()
        {
            [] => None,
            [(label, c)] if label == "Join Filter" => Some(c.as_str()),
            _ => return None,
        };
        let [outer_node, inner_node] = node.children.as_slice() else {
            return None;
        };
        let material = inner_node.name == "Materialize";
        let inner_node = if material {
            inner_node.children.first()?
        } else {
            inner_node
        };
        let scan_of = |n: &PlanNode| {
            let (table, alias) = node_relation(n)?;
            scans.iter().find(|s| s.alias == alias && s.table == table)
        };
        let (outer_scan, inner_scan) = (scan_of(outer_node)?, scan_of(inner_node)?);
        let outer = self.count_class_leaf(outer_node, outer_scan)?;
        let inner = self.count_class_leaf(inner_node, inner_scan)?;
        let loops = outer.rows.len();
        // An index's scan gives its rows in the index's order, not the
        // Seq Scan's they are held in: where the Limit stops one part way,
        // which rows it read is not known.
        let partly = |leaf: &LeafCounts, read: usize| {
            leaf.candidates.is_some_and(|n| n > 1) && (read < leaf.rows.len() || leaf.removed > 0)
        };
        // `single_match` (`ExecNestLoop`): an inner-unique join leaves its
        // inner side at the first match. The rows are in a Seq Scan's
        // order, so an index's scan is followed only where it reads one.
        let single = node.inner_unique;
        if single && inner.candidates.is_some_and(|n| n > 1) {
            return None;
        }
        let run = match cond {
            None if single => return None,
            None => run_class_loop(
                loops,
                &inner.removed_before,
                inner.removed,
                false,
                limited,
                |_, _| Some(true),
            )?,
            Some(c) => {
                if loops.checked_mul(inner.rows.len())? > MAX_COUNTED_PAIRS {
                    return None;
                }
                let defs = (
                    self.defined_table(&outer_scan.table)?,
                    self.defined_table(&inner_scan.table)?,
                );
                let prefixes = (rel_prefix(&outer_scan.alias), rel_prefix(&inner_scan.alias));
                let qual = secantus_pgplan::plan_relations_expression(
                    c,
                    &[
                        (outer_scan.alias.as_str(), prefixes.0.as_str(), &defs.0),
                        (inner_scan.alias.as_str(), prefixes.1.as_str(), &defs.1),
                    ],
                )
                .ok()?;
                let outer_rows = prefixed(&outer.rows, &outer_scan.alias);
                let inner_rows = prefixed(&inner.rows, &inner_scan.alias);
                run_class_loop(
                    loops,
                    &inner.removed_before,
                    inner.removed,
                    single,
                    limited,
                    |o, i| {
                        let mut pair = outer_rows[o].clone();
                        pair.extend(inner_rows[i].clone());
                        let v = secantus_pgplan::apply_row_expr(&qual, &pair).ok()?;
                        Some(matches!(v, Bson::Boolean(true)))
                    },
                )?
            }
        };
        if let Some((read, inner_read)) = run.stopped {
            if partly(&outer, read) || inner_read.is_some_and(|i| partly(&inner, i)) {
                return None;
            }
        }
        Some(ClassLoopCounts {
            outer,
            inner,
            loops: run.loops,
            run,
            filtered: cond.is_some(),
            offset,
        })
    }

    /// A left-deep chain of three or more tables whose join keys a WHERE
    /// constant's class holds (RP-1065), drawn as Nested Loops with no
    /// join clause (`class_constant_chain`), counted for EXPLAIN ANALYZE
    /// (RP-1571): with no clause every outer row joins every inner one,
    /// so each join returns the product of its sides' rows and runs its
    /// inner scan once per outer row, a scan run no times never executed.
    /// `None` for any other plan, a join with a qual, or a scan whose
    /// counts are not known.
    pub(crate) fn count_class_chain(
        &self,
        tree: &PlanNode,
        stmt: &secantus_pgplan::Statement,
    ) -> Option<ChainCounts> {
        let secantus_pgplan::Statement::Select(sel) = stmt else {
            return None;
        };
        let (outer_node, inners) = class_chain(tree)?;
        let chain = self.chain_class_constant(sel)?;
        let leaf = |n: &PlanNode| {
            let (table, alias) = node_relation(n)?;
            let scan = chain
                .scans
                .iter()
                .find(|s| s.alias == alias && s.table == table)?;
            self.count_class_leaf(n, scan)
        };
        let outer = leaf(outer_node)?;
        let mut rows = outer.rows.len();
        let mut joins = Vec::new();
        let mut leaves = Vec::new();
        for n in inners {
            let inner = leaf(n)?;
            let loops = rows;
            rows = rows.checked_mul(inner.rows.len())?;
            leaves.push(ChainLeaf {
                rows: loops.checked_mul(inner.rows.len())?,
                removed: loops.checked_mul(inner.removed)?,
                loops,
                counts: inner,
            });
            joins.push(rows);
        }
        Some(ChainCounts {
            outer,
            leaves,
            joins,
        })
    }

    /// After a class-constant join of `sel` ran (RP-1572): the dead
    /// entries its index scans met, marked as PostgreSQL's mark them
    /// (`kill_prior_tuple`, `_bt_killitems`), so that a later scan, and
    /// the counts EXPLAIN ANALYZE takes before its join runs, read no
    /// more of them than PostgreSQL's would. Its Nested Loop runs each
    /// scan in turn, an inner one only once the scans before it returned
    /// a row (`ExecNestLoop` asks the inner side for nothing until an
    /// outer row arrives); an Index Scan or an Index Only Scan marks what
    /// it met, a Seq Scan or a bitmap scan (`amgetbitmap`) nothing. The
    /// executor joins without reading any index, so the plan is the
    /// planner's: the narrow path's ([`Self::join_select_implied_estimate`]),
    /// the joined rows' Nested Loop ([`Self::class_join`]) or the chain's
    /// ([`Self::chain_class_constant`]). A join of another shape, or a hash
    /// or merge join over further equalities, marks nothing here.
    pub(crate) fn class_join_scanned(&self, sel: &secantus_pgplan::Select) -> PgWireResult<()> {
        if sel.limit == Some(0) {
            return Ok(());
        }
        // A heap with no dead version has nothing to mark: most joins
        // stop here, before any planning.
        let dead = |table: &str| {
            self.has_heap(table)
                && self
                    .with_heap_read(table, |h| h.has_dead_entries())
                    .unwrap_or(false)
        };
        let tables: Vec<String> = match (&sel.join, sel.sub.as_ref().map(|s| s.plan.as_ref())) {
            (Some(j), _) => vec![j.left.0.clone(), j.right.0.clone()],
            (None, Some(secantus_pgplan::Statement::JoinRows(j))) => {
                let mut out = Vec::new();
                join_leaf_tables(&j.tree, &mut out);
                out
            }
            _ => return Ok(()),
        };
        if !tables.iter().any(|t| dead(t)) {
            return Ok(());
        }
        // Each scan in the order the loops run them, with the B-tree an
        // Index Scan or Index Only Scan of it reads.
        let marking = |ix: Option<&crate::scan_estimate::ScanIndex>| {
            ix.filter(|ix| ix.bitmap.is_none() && ix.or_arms.is_empty())
                .map(|ix| ix.name.clone())
        };
        let runs: Vec<(crate::scan_estimate::ClassScan, Option<String>)> = if sel.join.is_some() {
            let (Some(plan), Some([a, b])) = (
                self.join_select_implied_estimate(sel),
                self.class_join_scans(sel),
            ) else {
                return self.param_join_scanned(sel);
            };
            let (plan, indexes) = (plan.0, plan.5);
            let (ia, ib) = (marking(indexes[0].as_ref()), marking(indexes[1].as_ref()));
            if plan.b_outer {
                vec![(b, ib), (a, ia)]
            } else {
                vec![(a, ia), (b, ib)]
            }
        } else if let Some(chain) = self.chain_class_constant(sel) {
            let mut runs = Vec::new();
            for scan in chain.scans {
                let index = chain
                    .indexes
                    .iter()
                    .find(|(alias, _)| *alias == scan.alias)
                    .and_then(|(_, ix)| ix.as_ref())
                    .map(|(name, _)| name.clone());
                runs.push((scan, index));
            }
            runs
        } else {
            let (Some(class), Some([a, b])) =
                (self.class_join(sel, false), self.class_join_scans(sel))
            else {
                return self.param_join_scanned(sel);
            };
            let crate::scan_estimate::ClassPath::Nest(plan) = &class.path else {
                return Ok(());
            };
            let (ia, ib) = (
                marking(class.indexes[0].as_ref()),
                marking(class.indexes[1].as_ref()),
            );
            if plan.b_outer {
                vec![(b, ib), (a, ia)]
            } else {
                vec![(a, ia), (b, ib)]
            }
        };
        for (scan, index) in runs {
            if let Some(name) = index.filter(|_| dead(&scan.table)) {
                if let Some(shape) = self
                    .btree_shapes(&scan.table)
                    .into_iter()
                    .find(|s| s.name == name)
                {
                    self.btree_key_scanned(&scan.table, &shape, &scan.filter, &[])?;
                }
            }
            // An expression comparison is not in the filter, so whether
            // the scan returned a row is not known: the scans after it
            // are left unmarked.
            if scan.exprs {
                return Ok(());
            }
            let returned = self
                .storage
                .count_matching(self.db(), &scan.table, &scan.filter, None)
                .map_err(|e| Self::storage_err("could not read", e))?;
            if returned == 0 {
                return Ok(());
            }
        }
        Ok(())
    }

    /// After a two-table join of `sel` ran as a Nested Loop whose inner
    /// side is an Index Scan or Index Only Scan parameterized by the outer
    /// row (`Index Cond: (a = e.a)`, RP-354's plan, the path
    /// [`Self::hash_join_estimate`] picks): the dead entries each run of
    /// the inner scan met, marked as PostgreSQL's executor marks them
    /// (`kill_prior_tuple`, `_bt_killitems`, RP-2020). The inner scan runs
    /// once per outer row with that row's key as its parameter; a NULL
    /// key makes its qual unsatisfiable (`_bt_preprocess_keys`), so it
    /// reads no index. A bitmap inner (`amgetbitmap`) marks nothing, and
    /// a join of another shape is left alone.
    fn param_join_scanned(&self, sel: &secantus_pgplan::Select) -> PgWireResult<()> {
        let Some((_, _, _, pick, indexes)) = self.hash_join_estimate(sel) else {
            return Ok(());
        };
        let crate::scan_estimate::JoinPick::NestParam {
            b_outer,
            bitmap: None,
            ..
        } = pick
        else {
            return Ok(());
        };
        if crate::scan_estimate::has_expr_join_key(sel) {
            return Ok(());
        }
        let Some(index) = indexes[1].as_ref().filter(|ix| ix.or_arms.is_empty()) else {
            return Ok(());
        };
        let Some((l, r)) = crate::explain::join_key_texts(sel) else {
            return Ok(());
        };
        let (outer, inner) = if b_outer { (r, l) } else { (l, r) };
        let (Some((outer_alias, outer_col)), Some((inner_alias, inner_col))) =
            (outer.split_once('.'), inner.split_once('.'))
        else {
            return Ok(());
        };
        let (Some(outer_table), Some(inner_table)) = (
            join_alias_table(sel, outer_alias),
            join_alias_table(sel, inner_alias),
        ) else {
            return Ok(());
        };
        if !self.has_heap(&inner_table)
            || !self
                .with_heap_read(&inner_table, |h| h.has_dead_entries())
                .unwrap_or(false)
        {
            return Ok(());
        }
        let (Some(outer_def), Some(inner_def)) = (
            self.defined_table(&outer_table),
            self.defined_table(&inner_table),
        ) else {
            return Ok(());
        };
        let (Some(outer_field), Some(inner_field)) =
            (outer_def.field_of(outer_col), inner_def.field_of(inner_col))
        else {
            return Ok(());
        };
        let Some(shape) = self
            .btree_shapes(&inner_table)
            .into_iter()
            .find(|s| s.name == index.name)
        else {
            return Ok(());
        };
        // The outer rows: the outer scan's, as EXPLAIN ANALYZE counts
        // them. Where they are not known, nothing is marked.
        let outer_rows = match self.leaf_scan_rows(sel, &outer_table, outer_alias) {
            Some((rows, _)) => Some(rows),
            None => self.preserved_leaf_rows(sel, &outer_table, outer_alias),
        };
        let Some(outer_rows) = outer_rows else {
            return Ok(());
        };
        let mut seen: Vec<Bson> = Vec::new();
        for d in outer_rows {
            let Some(v) = d.get(&outer_field).filter(|v| !matches!(v, Bson::Null)) else {
                continue;
            };
            // Marking is idempotent: a key met once is marked.
            if seen.contains(v) {
                continue;
            }
            seen.push(v.clone());
            let mut filter = Document::new();
            filter.insert(inner_field.clone(), v.clone());
            self.btree_key_scanned(&inner_table, &shape, &filter, &[])?;
        }
        Ok(())
    }

    /// The rows a LEFT join's preserved side's scan of `alias` returns,
    /// the WHERE's conjuncts over it pushed down
    /// ([`Self::join_leaf_scan_filter_with`]). `None` where no predicate
    /// of it is found.
    fn preserved_leaf_rows(
        &self,
        sel: &secantus_pgplan::Select,
        table: &str,
        alias: &str,
    ) -> Option<Vec<Document>> {
        let filter = self.join_leaf_scan_filter_with(sel, alias, true)?;
        if filter.is_empty() {
            return None;
        }
        let empty = secantus_core::vars::Vars::new();
        let in_sets = secantus_core::query::InSets::prepare(&filter);
        let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
        let mut kept = Vec::new();
        for d in self.table_docs(table).ok()? {
            if secantus_core::query::matches(&d, &filter, &empty, None).ok()? {
                kept.push(d);
            }
        }
        Some(kept)
    }

    /// One run of a class-constant join's scan `n`.
    fn count_class_leaf(
        &self,
        n: &PlanNode,
        scan: &crate::scan_estimate::ClassScan,
    ) -> Option<LeafCounts> {
        let detail = |n: &PlanNode, label: &str| {
            n.details
                .iter()
                .find(|(k, _)| k == label)
                .map(|(_, v)| v.clone())
        };
        if n.details
            .iter()
            .any(|(k, _)| !["Output", "Index Cond", "Recheck Cond", "Filter"].contains(&k.as_str()))
        {
            return None;
        }
        let text = detail(n, "Filter");
        // The conjuncts an index can serve, as one flat `$and`.
        let mut conjuncts = Vec::new();
        flat_conjuncts(&scan.filter, &mut conjuncts);
        conjuncts.retain(|c| c.keys().all(|k| !k.starts_with('$')));
        let mut flat = Document::new();
        flat.insert(
            "$and",
            conjuncts
                .into_iter()
                .map(Bson::Document)
                .collect::<Vec<_>>(),
        );
        // The index quals, which must be the ones the plan prints.
        let quals_of = |index: &str, cond: &str| {
            let quals = self.user_index_quals(index, &flat)?;
            let ops: usize = quals
                .iter()
                .flat_map(|q| q.values())
                .map(|v| match v {
                    Bson::Document(d) if d.keys().all(|k| k.starts_with('$')) => d.len(),
                    _ => 1,
                })
                .sum();
            (crate::explain::split_conjuncts(cond).len() == ops).then_some(quals)
        };
        let index_name = |name: &str, prefix: &str| {
            let (index, _) = name.strip_prefix(prefix)?.split_once(" on ")?;
            Some(index.to_string())
        };
        // An index-only or bitmap scan counts the dead versions' entries
        // not yet marked so, read from the index's page model (RP-1572):
        // the counts are taken before the join runs, and the join's index
        // scans mark what they meet as they go (`_bt_killitems`).
        // What the index gives is read before the rows are: that read
        // prunes the table's pages.
        let (mut heap_fetches, mut bitmap, mut candidates, mut fetched) = (None, None, None, None);
        if n.name.starts_with("Seq Scan on ") && n.children.is_empty() {
            text.as_ref()?;
        } else if let Some(index) = index_name(&n.name, "Index Scan using ") {
            let quals = quals_of(&index, &detail(n, "Index Cond")?)?;
            if !self.has_heap(&scan.table) {
                return None;
            }
            let live = self.user_index_live_ctids(&scan.table, &quals)?.len();
            (fetched, candidates) = (Some(live), Some(live));
        } else if let Some(index) = index_name(&n.name, "Index Only Scan using ") {
            quals_of(&index, &detail(n, "Index Cond")?)?;
            if text.is_some() {
                return None;
            }
            let (tids, not_visible) = self.user_index_ctids(&scan.table, &index, &flat)?;
            (heap_fetches, candidates) = (Some(not_visible), Some(tids.len()));
        } else if let ("Bitmap Heap Scan", [child]) =
            (n.name.split(" on ").next()?, n.children.as_slice())
        {
            let index = child.name.strip_prefix("Bitmap Index Scan on ")?;
            quals_of(index, &detail(child, "Index Cond")?)?;
            if !self.has_heap(&scan.table) {
                return None;
            }
            let b = self.user_bitmap_heap(&scan.table, &[(index, &flat)], text.is_some())?;
            let tuples = *b.tuples.first()?;
            (fetched, candidates) = (b.rechecked, Some(tuples));
            bitmap = Some((tuples, b.blocks));
        } else {
            return None;
        }
        // An expression comparison is in the Filter the plan prints, not
        // in the stored filter.
        let expr = if scan.exprs {
            let def = self.defined_table(&scan.table)?;
            Some(secantus_pgplan::plan_check_expression(text.as_ref()?, &def).ok()?)
        } else {
            None
        };
        let empty = secantus_core::vars::Vars::new();
        let in_sets = secantus_core::query::InSets::prepare(&scan.filter);
        let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
        let (mut rows, mut removed_before, mut rejected) = (Vec::new(), Vec::new(), 0usize);
        for d in self.table_docs(&scan.table).ok()? {
            let mut kept = secantus_core::query::matches(&d, &scan.filter, &empty, None).ok()?;
            if let (true, Some(e)) = (kept, &expr) {
                let v = secantus_pgplan::apply_row_expr(e, &d).ok()?;
                kept = matches!(v, Bson::Boolean(true));
            }
            if kept {
                removed_before.push(rejected);
                rows.push(d);
            } else {
                rejected += 1;
            }
        }
        // An index's scan rejects only among the rows it fetched, all of
        // them returned where it has no Filter.
        let removed = match (candidates, fetched) {
            (None, _) => rejected,
            (Some(_), Some(f)) if text.is_some() => f.checked_sub(rows.len())?,
            (Some(_), Some(f)) if f != rows.len() => return None,
            _ => 0,
        };
        if candidates.is_some() {
            removed_before = vec![removed; rows.len()];
        }
        Some(LeafCounts {
            rows,
            removed_before,
            removed,
            candidates,
            heap_fetches,
            bitmap,
        })
    }
}

/// The table a two-table join of `sel` reads under `alias`: a narrow
/// join's side, or a joined-rows leaf whose columns carry the alias.
fn join_alias_table(sel: &secantus_pgplan::Select, alias: &str) -> Option<String> {
    use secantus_pgplan::joins::{JoinNode, SEP};
    if let Some(j) = &sel.join {
        if j.left_sub.is_some() || j.right_sub.is_some() {
            return None;
        }
        return [&j.left, &j.right]
            .into_iter()
            .find(|(_, a)| a == alias)
            .map(|(t, _)| t.clone());
    }
    let secantus_pgplan::Statement::JoinRows(rows) = sel.sub.as_ref()?.plan.as_ref() else {
        return None;
    };
    let JoinNode::Join { left, right, .. } = &rows.tree else {
        return None;
    };
    let prefix = format!("{alias}{SEP}");
    [left.as_ref(), right.as_ref()].into_iter().find_map(|n| {
        let JoinNode::Leaf { plan, columns, .. } = n else {
            return None;
        };
        let secantus_pgplan::Statement::Select(leaf) = plan.as_ref() else {
            return None;
        };
        columns
            .iter()
            .any(|(k, _)| k.starts_with(&prefix))
            .then(|| leaf.table.clone())
    })
}

/// The tables a join's leaves scan, in the join's order: each leaf that
/// is a plain read of one table ([`PgHandler::class_join_scanned`]).
fn join_leaf_tables(node: &secantus_pgplan::joins::JoinNode, out: &mut Vec<String>) {
    use secantus_pgplan::joins::JoinNode;
    match node {
        JoinNode::Leaf { plan, .. } => {
            if let secantus_pgplan::Statement::Select(s) = plan.as_ref() {
                out.push(s.table.clone());
            }
        }
        JoinNode::Join { left, right, .. } => {
            join_leaf_tables(left, out);
            join_leaf_tables(right, out);
        }
        JoinNode::Lateral { .. } => {}
    }
}

/// The class-constant Nested Loop [`PgHandler::count_class_loop`] counts:
/// `tree`, or the node under its Sort or Aggregate. `implied_nest_loop`
/// marks it by `skip_cond`.
fn class_loop(tree: &PlanNode) -> Option<&PlanNode> {
    let node = match tree.children.as_slice() {
        [only] if tree.name == "Sort" || tree.name == "Aggregate" => only,
        [only] if tree.name == "Limit" && tree.details.is_empty() => only,
        _ => tree,
    };
    (node.name == "Nested Loop" && node.skip_cond).then_some(node)
}

/// A class-constant chain's join under `tree` (RP-1571): its outermost
/// scan, and its inner scans from the lowest join up. Every join a Nested
/// Loop with no clause and no qual, its inner side a bare scan, the chain
/// three tables or more.
fn class_chain(tree: &PlanNode) -> Option<(&PlanNode, Vec<&PlanNode>)> {
    let mut inners = Vec::new();
    let mut node = tree;
    while node.name == "Nested Loop" {
        let [outer, inner] = node.children.as_slice() else {
            return None;
        };
        if !node.skip_cond
            || node.details.iter().any(|(k, _)| k != "Output")
            || !inner.children.is_empty()
        {
            return None;
        }
        inners.push(inner);
        node = outer;
    }
    if inners.len() < 2 || !node.children.is_empty() {
        return None;
    }
    inners.reverse();
    Some((node, inners))
}

/// A scan's table and alias, a bitmap heap scan's too.
fn node_relation(n: &PlanNode) -> Option<(String, String)> {
    let prop = |k: &str| n.props.iter().find(|(p, _)| p == k).map(|(_, v)| v.clone());
    let table = prop("Relation Name")?;
    let alias = prop("Alias").unwrap_or_else(|| table.clone());
    Some((table, alias))
}

/// `filter`'s conjuncts, every nested `$and` opened, one field each.
fn flat_conjuncts(filter: &Document, out: &mut Vec<Document>) {
    for (k, v) in filter {
        match v {
            Bson::Array(arms) if k == "$and" => {
                for arm in arms.iter().filter_map(Bson::as_document) {
                    flat_conjuncts(arm, out);
                }
            }
            _ => {
                let mut d = Document::new();
                d.insert(k.clone(), v.clone());
                out.push(d);
            }
        }
    }
}

/// What one run of a class-constant join's scan counted.
struct LeafCounts {
    /// The rows it returns, a Seq Scan's in the order it reads them.
    rows: Vec<Document>,
    /// How many rows its Filter had rejected by each of those.
    removed_before: Vec<usize>,
    removed: usize,
    /// The index tuples or rows an index gives it; `None` for a Seq Scan.
    candidates: Option<usize>,
    /// An index-only scan's heap fetches.
    heap_fetches: Option<usize>,
    /// A bitmap scan's index tuples, and its heap pages.
    bitmap: Option<(usize, crate::explain::HeapBlocks)>,
}

/// What running a class-constant join's loop counted, over every loop.
#[derive(Debug, Default, PartialEq)]
struct ClassRun {
    /// The outer rows it read, each one inner scan's run.
    loops: usize,
    /// Where a Limit stopped it: the outer rows read, and the inner rows
    /// the last run read where one did.
    stopped: Option<(usize, Option<usize>)>,
    joined: usize,
    /// The pairs its Join Filter rejected.
    rejected: usize,
    /// The rows the inner side returned, and its Filter's rejections.
    fetched: usize,
    removed: usize,
    /// How far a Materialize read its scan: rows and rejections.
    deepest: (usize, usize),
}

/// What [`PgHandler::count_class_loop`] counted.
pub(crate) struct ClassLoopCounts {
    outer: LeafCounts,
    inner: LeafCounts,
    run: ClassRun,
    loops: usize,
    filtered: bool,
    /// The offset of the Limit over the loop, whose rows it returns none
    /// of.
    offset: usize,
}

/// One inner scan of a class-constant chain, over all its runs.
struct ChainLeaf {
    counts: LeafCounts,
    rows: usize,
    removed: usize,
    loops: usize,
}

/// What [`PgHandler::count_class_chain`] counted: the outermost scan, then
/// each join's inner scan and the rows each join returned, from the
/// lowest join up.
pub(crate) struct ChainCounts {
    outer: LeafCounts,
    leaves: Vec<ChainLeaf>,
    joins: Vec<usize>,
}

/// `ExecNestLoop` over `loops` outer rows: each reads the inner rows (its
/// scan having rejected `removed_before[i]` by the `i`th, `removed` by
/// its end) and leaves them at its first match under `single`. A Limit
/// asks for `stop` rows (RP-1571), and the loop reads nothing past the
/// one that makes them. `None` where `holds` errors or a count overflows.
fn run_class_loop(
    loops: usize,
    removed_before: &[usize],
    removed: usize,
    single: bool,
    stop: Option<usize>,
    holds: impl Fn(usize, usize) -> Option<bool>,
) -> Option<ClassRun> {
    let n_inner = removed_before.len();
    let mut run = ClassRun::default();
    if stop == Some(0) {
        run.stopped = Some((0, None));
        return Some(run);
    }
    for o in 0..loops {
        run.loops += 1;
        let mut read = (n_inner, removed);
        let mut halted = false;
        for (i, before) in removed_before.iter().enumerate() {
            if !holds(o, i)? {
                run.rejected += 1;
                continue;
            }
            run.joined += 1;
            halted = stop == Some(run.joined);
            if single || halted {
                read = (i + 1, *before);
                break;
            }
        }
        run.fetched = run.fetched.checked_add(read.0)?;
        run.removed = run.removed.checked_add(read.1)?;
        run.deepest = run.deepest.max(read);
        if halted {
            run.stopped = Some((o + 1, Some(read.0)));
            break;
        }
    }
    Some(run)
}

/// Print a class-constant join's counts onto the loop they were counted
/// over. `actual` is the rows the join returned, where the statement's
/// own rows are the join's: counts that disagree print nothing.
pub(crate) fn apply_class_loop(
    tree: &mut PlanNode,
    counts: &ClassLoopCounts,
    actual: Option<usize>,
) {
    let (run, loops) = (&counts.run, counts.loops);
    // A Limit returns the rows the loop gave it past its offset.
    let returned = run.joined.saturating_sub(counts.offset);
    if actual.is_some_and(|n| n != returned) || class_loop(tree).is_none() {
        return;
    }
    // The outer scan's rows, and the Nested Loop's runs: none where a
    // LIMIT 0 asked for nothing.
    let (outer_rows, runs) = match run.stopped {
        Some((0, _)) => ((0, 0), 0),
        Some((read, _)) => ((read, counts.outer.removed_before[read - 1]), 1),
        None => ((counts.outer.rows.len(), counts.outer.removed), 1),
    };
    let node = if tree.name == "Nested Loop" {
        tree
    } else {
        let node = &mut tree.children[0];
        node.actual_rows = Some(run.joined);
        node.actual_loops = Some(runs);
        node
    };
    if counts.filtered {
        node.join_filter_removed = Some(run.rejected);
    }
    apply_class_leaf(&mut node.children[0], &counts.outer, outer_rows, runs);
    let inner = &mut node.children[1];
    if inner.name == "Materialize" {
        inner.actual_rows = Some(averaged(run.fetched, loops));
        inner.actual_loops = Some(loops);
        // It reads its input once, if at all.
        apply_class_leaf(
            &mut inner.children[0],
            &counts.inner,
            run.deepest,
            loops.min(1),
        );
    } else {
        apply_class_leaf(inner, &counts.inner, (run.fetched, run.removed), loops);
    }
}

/// Print a class-constant chain's counts onto its joins and scans
/// (RP-1571), where `actual`, the rows the statement returned, are the
/// rows its top join counted.
pub(crate) fn apply_class_chain(tree: &mut PlanNode, counts: &ChainCounts, actual: usize) {
    if counts.joins.last() != Some(&actual) || counts.joins.len() != counts.leaves.len() {
        return;
    }
    fn apply(node: &mut PlanNode, counts: &ChainCounts, level: usize) {
        node.actual_rows = Some(counts.joins[level]);
        node.actual_loops = Some(1);
        let leaf = &counts.leaves[level];
        apply_class_leaf(
            &mut node.children[1],
            &leaf.counts,
            (leaf.rows, leaf.removed),
            leaf.loops,
        );
        let outer = &mut node.children[0];
        if level == 0 {
            let returned = (counts.outer.rows.len(), counts.outer.removed);
            apply_class_leaf(outer, &counts.outer, returned, 1);
        } else {
            apply(outer, counts, level - 1);
        }
    }
    if class_chain(tree).is_some_and(|(_, inners)| inners.len() == counts.joins.len()) {
        apply(tree, counts, counts.joins.len() - 1);
    }
}

/// [`per_loop`], zero for a node never executed.
fn averaged(total: usize, loops: usize) -> usize {
    if loops == 0 {
        0
    } else {
        per_loop(total, loops)
    }
}

/// Print a scan's counts: the rows it returned and those its Filter
/// removed over all its `loops`, printed per loop, as its recheck's are;
/// its heap fetches and its heap pages, which `ExplainNode` prints whole.
fn apply_class_leaf(
    n: &mut PlanNode,
    leaf: &LeafCounts,
    (rows, removed): (usize, usize),
    loops: usize,
) {
    n.actual_rows = Some(averaged(rows, loops));
    n.actual_loops = Some(loops);
    n.heap_fetches = leaf.heap_fetches.map(|f| f * loops);
    if leaf.heap_fetches.is_none() {
        n.removed_by_filter = Some(averaged(removed, loops));
    }
    if let Some((tuples, blocks)) = leaf.bitmap {
        n.heap_blocks = Some(crate::explain::HeapBlocks {
            exact: blocks.exact * loops,
            lossy: blocks.lossy * loops,
            recheck_removed: blocks.recheck_removed * loops.min(1),
        });
        let scan = &mut n.children[0];
        scan.actual_rows = Some(tuples * loops.min(1));
        scan.actual_loops = Some(loops);
    }
}

/// The most pairs a nested loop's filter is evaluated over to count it.
const MAX_COUNTED_PAIRS: usize = 4_000_000;

/// The field prefix a relation's row takes in a joined row.
fn rel_prefix(alias: &str) -> String {
    format!("__rel__.{alias}.")
}

/// Each row's fields under its relation's prefix.
fn prefixed(docs: &[Document], alias: &str) -> Vec<Document> {
    let prefix = rel_prefix(alias);
    docs.iter()
        .map(|d| {
            d.iter()
                .map(|(k, v)| (format!("{prefix}{k}"), v.clone()))
                .collect()
        })
        .collect()
}

/// Every pair of rows run through `holds`, as `ExecNestLoop`'s `ExecQual`
/// runs a Join Filter: the pairs it kept, and the joined rows (each outer
/// row's kept pairs, or for a LEFT join its one null-extended row). A pair
/// counts as kept only where the qual is true; false and NULL both reject
/// it. `None` where the qual errors on a pair.
fn cross(
    outer: &[Document],
    inner: &[Document],
    holds: impl Fn(&Document) -> Option<bool>,
    left: bool,
) -> Option<(usize, Vec<Document>)> {
    let mut kept = 0usize;
    let mut rows = Vec::new();
    for o in outer {
        let mut here = 0usize;
        for i in inner {
            let mut pair = o.clone();
            pair.extend(i.clone());
            if holds(&pair)? {
                here += 1;
                rows.push(pair);
            }
        }
        kept += here;
        if left && here == 0 {
            rows.push(o.clone());
        }
    }
    Some((kept, rows))
}

/// A nested loop's outer side counted: a scan, or a lower join.
enum OuterCounts {
    Scan {
        rows: Vec<Document>,
        read: usize,
        rels: Vec<(String, String)>,
    },
    Join(Box<NestCounts>),
    /// A lower Hash Join (RP-390).
    Hash(Box<HashCounts>),
}

/// What running a Merge Join counted on one side.
struct MergeSideCounts {
    /// The tuples the merge fetched from the Sort.
    fetched: usize,
    /// The Sort's `maxSpace`, in bytes.
    space: usize,
    /// The rows the scan read, and those its Filter kept.
    read: usize,
    kept: usize,
}

/// What running a Hash Join counted at each of its nodes.
struct HashCounts {
    n_outer: usize,
    outer_read: usize,
    n_inner: usize,
    inner_read: usize,
    /// The tuples the Hash node put in its table.
    hashed: usize,
    /// Its table's buckets and memory; `None` where the Hash never
    /// executed (an empty outer side stopped the join first, RP-1771).
    info: Option<HashInfo>,
    /// Whether the outer side ran: not where an empty hash table stopped
    /// the join before it was read (RP-1771).
    outer_run: bool,
    /// The rows the join returned.
    joined: usize,
    /// Those rows, each relation's fields under its prefix (a lower
    /// join's only; empty at the top).
    rows: Vec<Document>,
    /// `(table, alias)` of the outer and the inner relation.
    rels: Vec<(String, String)>,
    /// The outer side's counts where it is a join (RP-978), not a scan.
    outer_join: Option<OuterCounts>,
    /// The pairs its Join Filter rejected, where it has one (RP-390).
    filter_removed: Option<usize>,
}

/// Print `counts` onto the Hash Join they were counted over.
fn apply_hash_counts(tree: &mut PlanNode, counts: &HashCounts) {
    let removed =
        |read: usize, kept: usize, n: &PlanNode| (!n.details.is_empty()).then(|| read - kept);
    tree.join_filter_removed = counts.filter_removed;
    let outer = &mut tree.children[0];
    match &counts.outer_join {
        Some(OuterCounts::Join(j)) => apply_nest_counts(outer, j),
        Some(OuterCounts::Hash(h)) => apply_hash_counts(outer, h),
        _ => outer.removed_by_filter = removed(counts.outer_read, counts.n_outer, outer),
    }
    outer.actual_rows = Some(counts.n_outer);
    if !counts.outer_run {
        outer.actual_loops = Some(0);
    }
    let hash = &mut tree.children[1];
    hash.actual_rows = Some(counts.hashed);
    hash.hash_info = counts.info;
    let hash_run = counts.info.is_some();
    if !hash_run {
        hash.actual_loops = Some(0);
    }
    let scan = &mut hash.children[0];
    scan.removed_by_filter = removed(counts.inner_read, counts.n_inner, scan);
    scan.actual_rows = Some(counts.n_inner);
    if !hash_run {
        scan.actual_loops = Some(0);
    }
}

/// What running a plain nested loop counted at each of its nodes.
struct NestCounts {
    outer: OuterCounts,
    n_inner: usize,
    inner_read: usize,
    material: bool,
    kept: usize,
    pairs: usize,
    filtered: bool,
    /// The rows the join returned.
    joined: usize,
    /// Those rows, each relation's fields under its prefix (a lower
    /// join's only; empty at the top).
    rows: Vec<Document>,
    /// `(table, alias)` of each relation the join reads.
    rels: Vec<(String, String)>,
}

/// Print `counts` onto the join they were counted over.
fn apply_nest_counts(tree: &mut PlanNode, counts: &NestCounts) {
    let removed =
        |read: usize, kept: usize, n: &PlanNode| (!n.details.is_empty()).then(|| read - kept);
    let n_outer = match &counts.outer {
        OuterCounts::Scan { rows, read, .. } => {
            let o = &mut tree.children[0];
            o.removed_by_filter = removed(*read, rows.len(), o);
            o.actual_rows = Some(rows.len());
            rows.len()
        }
        OuterCounts::Join(j) => {
            let o = &mut tree.children[0];
            apply_nest_counts(o, j);
            o.actual_rows = Some(j.joined);
            j.joined
        }
        OuterCounts::Hash(h) => {
            let o = &mut tree.children[0];
            apply_hash_counts(o, h);
            o.actual_rows = Some(h.joined);
            h.joined
        }
    };
    if counts.filtered {
        tree.join_filter_removed = Some(counts.pairs - counts.kept);
    }
    let (n_inner, inner_read) = (counts.n_inner, counts.inner_read);
    let inner = &mut tree.children[1];
    inner.actual_rows = Some(n_inner);
    inner.actual_loops = Some(n_outer);
    if counts.material {
        // A Materialize reads its input once.
        let scan = &mut inner.children[0];
        scan.removed_by_filter = removed(inner_read, n_inner, scan);
        scan.actual_rows = Some(n_inner);
    } else {
        // Rescanned bare, it filters its table on every loop: the
        // per-loop count `ExplainNode` prints is one loop's.
        inner.removed_by_filter = removed(inner_read, n_inner, inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1000 rows of `(int, 'vN')` (a 23-byte minimal tuple) in a fresh
    /// table: PostgreSQL 15.19 prints `Buckets: 1024  Batches: 1  Memory
    /// Usage: 47kB` (1000 x (16 + 23) + 1024 x 8 = 47192 bytes).
    /// Three inner rows, the scan rejecting 2, 5 and 9 rows by each and
    /// 11 in all.
    #[test]
    fn a_unique_inner_side_is_left_at_its_first_match() {
        let before = [2, 5, 9];
        let hit = |o: usize, i: usize| Some(o == i);
        let run = run_class_loop(2, &before, 11, true, None, hit).unwrap();
        assert_eq!((run.joined, run.rejected), (2, 1));
        assert_eq!((run.fetched, run.removed), (1 + 2, 2 + 5));
        assert_eq!(run.deepest, (2, 5));
        // An outer row that matches nothing reads to the end.
        let run = run_class_loop(4, &before, 11, true, None, hit).unwrap();
        assert_eq!((run.joined, run.deepest), (3, (3, 11)));
        // Any other join reads every row on every loop.
        let run = run_class_loop(2, &before, 11, false, None, hit).unwrap();
        assert_eq!((run.joined, run.rejected), (2, 4));
        assert_eq!((run.fetched, run.removed), (6, 22));
        let none = run_class_loop(0, &before, 11, false, None, hit).unwrap();
        assert_eq!(none, ClassRun::default());
    }

    /// A Limit's rows (RP-1571): the loop reads no row past the one that
    /// makes them, and a LIMIT 0 reads none at all.
    #[test]
    fn a_limit_stops_the_loop_at_its_last_row() {
        let before = [2, 5, 9];
        let every = |_: usize, _: usize| Some(true);
        // Four rows of 2 x 3: the first outer row's three, then the
        // second's first, its scan having rejected 2 rows by then.
        let run = run_class_loop(2, &before, 11, false, Some(4), every).unwrap();
        assert_eq!(
            (run.joined, run.loops, run.stopped),
            (4, 2, Some((2, Some(1))))
        );
        assert_eq!((run.fetched, run.removed), (3 + 1, 11 + 2));
        // A Limit past the join's rows reads it all.
        let run = run_class_loop(2, &before, 11, false, Some(7), every).unwrap();
        assert_eq!((run.joined, run.loops, run.stopped), (6, 2, None));
        assert_eq!((run.fetched, run.removed), (6, 22));
        // Exactly its rows: stopped at the last, its rejections after it
        // unread.
        let run = run_class_loop(2, &before, 11, false, Some(6), every).unwrap();
        assert_eq!((run.stopped, run.removed), (Some((2, Some(3))), 11 + 9));
        let none = run_class_loop(2, &before, 11, false, Some(0), every).unwrap();
        assert_eq!(
            (none.joined, none.loops, none.stopped),
            (0, 0, Some((0, None)))
        );
    }

    #[test]
    fn a_thousand_narrow_rows_take_47kb() {
        let space = 4096 * 1024 * 2;
        let buckets = initial_buckets(1000.0, 6, space).expect("one batch");
        assert_eq!(buckets, 1024);
        let info = build_hash(&[23; 1000], buckets, space).expect("one batch");
        assert_eq!(info.buckets, 1024);
        assert_eq!(info.peak_bytes, 47192);
        assert_eq!(info.text(), "Buckets: 1024  Batches: 1  Memory Usage: 47kB");
    }

    /// More rows than the estimate: the buckets double while it builds.
    #[test]
    fn an_underestimate_grows_the_buckets() {
        let space = 4096 * 1024 * 2;
        let info = build_hash(&[23; 3000], 1024, space).expect("one batch");
        assert_eq!(info.buckets, 4096);
        assert_eq!(
            info.text(),
            format!(
                "Buckets: 4096 (originally 1024)  Batches: 1  Memory Usage: {}kB",
                (3000 * 39 + 4096 * 8usize).div_ceil(1024)
            )
        );
    }

    /// 1,025 tuples into 1,024 buckets do not grow them: PostgreSQL 15.20
    /// prints `Buckets: 1024  Batches: 1` for a hashed side estimated at
    /// 1,024 rows that returns 1,025 (a private cluster, 2026-11-29). The
    /// 1,026th does.
    #[test]
    fn the_buckets_grow_only_past_one_tuple_a_bucket() {
        let space = 4096 * 1024 * 2;
        assert_eq!(build_hash(&[23; 1025], 1024, space).unwrap().buckets, 1024);
        assert_eq!(build_hash(&[23; 1026], 1024, space).unwrap().buckets, 2048);
    }

    /// A table past the memory budget would add batches: not modelled.
    #[test]
    fn a_table_past_hash_mem_is_refused() {
        assert_eq!(initial_buckets(1_000_000.0, 100, 64 * 1024), None);
        assert_eq!(build_hash(&[100; 2000], 1024, 64 * 1024), None);
    }

    #[test]
    fn a_rescanned_nodes_rows_are_the_rounded_average() {
        assert_eq!(per_loop(499_500, 1000), 500);
        assert_eq!(per_loop(10, 4), 2);
        assert_eq!(per_loop(14, 4), 4);
    }

    /// Each figure a private PostgreSQL 15.20 cluster printed for these
    /// tuple lengths at the default `work_mem` (RP-1033).
    #[test]
    fn a_quicksort_holds_its_array_and_its_tuples() {
        let kb =
            |lens: &[usize], n: usize| tuplesort_space(lens, n, 4096).map(|b| b.div_ceil(1024));
        // 1000 x `(int, 'vN')`, 23 bytes: 24,592 + 1000 x 48.
        assert_eq!(kb(&[23; 1000], 1000), Some(71));
        // 1000 x `(int, 'vN', 'vNx')`, 27 bytes: 1000 x 56.
        assert_eq!(kb(&[27; 1000], 1000), Some(79));
        // 1000 pass-by-value datums: the array alone.
        assert_eq!(kb(&[], 1000), Some(25));
        // 5000 rows double the array twice, to 8192 SortTuples.
        assert_eq!(kb(&[24; 5000], 5000), Some(427));
        assert_eq!(kb(&[28; 5000], 5000), Some(466));
    }

    /// Past `work_mem` the sort goes to tape: not modelled.
    #[test]
    fn a_sort_past_work_mem_is_refused() {
        assert_eq!(tuplesort_space(&[23; 1000], 1000, 64), None);
        assert_eq!(tuplesort_space(&[23; 1000], 1000, 128), Some(72592));
    }

    /// aset.c rounds a chunk to a power of two, generation.c to `MAXALIGN`
    /// (RP-1296).
    #[test]
    fn a_tuples_chunk_is_its_contexts() {
        assert_eq!(chunk_space(23, TupleContext::Generation), 48);
        assert_eq!(chunk_space(23, TupleContext::AllocSet), 48);
        assert_eq!(chunk_space(81, TupleContext::Generation), 112);
        assert_eq!(chunk_space(81, TupleContext::AllocSet), 144);
        assert_eq!(chunk_space(3, TupleContext::AllocSet), 24);
        assert_eq!(chunk_space(9000, TupleContext::AllocSet), 9016);
    }

    /// A bounded sort keeps `bound` tuples; building its heap,
    /// `make_bounded_heap` frees a tuple it discards but not the top a new
    /// one displaces, so input in reverse order leaves each displaced tuple
    /// counted (RP-1296).
    #[test]
    fn a_bounded_heap_counts_the_tops_it_displaced() {
        let run = |keys: &[i32], bound: usize| {
            let mut cmp = |a: usize, b: usize| keys[a].cmp(&keys[b]);
            tuplesort_run(
                &vec![48; keys.len()],
                4096,
                Some((bound, &mut cmp as SortCmp<'_>)),
            )
        };
        // Ascending: every tuple past the third is discarded, and freed.
        assert_eq!(
            run(&[1, 2, 3, 4, 5, 6, 7], 3),
            Some(SortRun {
                space: 24_592 + 3 * 48,
                top_n: true
            })
        );
        // Descending: 4, 3, 2 and 1 each displace the top, left counted.
        assert_eq!(
            run(&[7, 6, 5, 4, 3, 2, 1], 3),
            Some(SortRun {
                space: 24_592 + 7 * 48,
                top_n: true
            })
        );
        // Once bounded, a displaced top is freed: the eighth tuple, 0,
        // frees 3, the heap's top.
        assert_eq!(
            run(&[7, 6, 5, 4, 3, 2, 1, 0], 3),
            Some(SortRun {
                space: 24_592 + 7 * 48,
                top_n: true
            })
        );
        // Six tuples never pass twice the bound: a quicksort.
        assert_eq!(
            run(&[6, 5, 4, 3, 2, 1], 3),
            Some(SortRun {
                space: 24_592 + 6 * 48,
                top_n: false
            })
        );
    }

    fn texts(groups: &[(&str, usize)]) -> Vec<Option<Bson>> {
        let mut v = Vec::new();
        for (t, n) in groups {
            for _ in 0..*n {
                v.push((!t.is_empty()).then(|| Bson::String(t.to_string())));
            }
        }
        v
    }

    const INNER: MergeKind = MergeKind {
        fill_outer: false,
        fill_inner: false,
        anti: false,
        single_match: false,
        skip_mark_restore: false,
    };

    /// `e.b = e2.b || 'x'`: no key matches, and the merge stops reading
    /// the inner side at the first `v9x` once the outer side runs out.
    #[test]
    fn a_merge_with_no_match_stops_at_the_outer_end() {
        let names: Vec<String> = (0..10).map(|i| format!("v{i}")).collect();
        let xs: Vec<String> = (0..10).map(|i| format!("v{i}x")).collect();
        let outer = texts(&names.iter().map(|n| (n.as_str(), 100)).collect::<Vec<_>>());
        let inner = texts(&xs.iter().map(|n| (n.as_str(), 100)).collect::<Vec<_>>());
        let r = replay_merge_join(&outer, &inner, INNER).expect("replayed");
        assert_eq!(
            r,
            MergeReplay {
                outer: 1000,
                inner: 901,
                rows: 0
            }
        );
        let left = MergeKind {
            fill_outer: true,
            ..INNER
        };
        let r = replay_merge_join(&outer, &inner, left).expect("replayed");
        assert_eq!(
            r,
            MergeReplay {
                outer: 1000,
                inner: 901,
                rows: 1000
            }
        );
    }

    /// Ten groups of a hundred on each side: each outer row re-reads its
    /// group after the mark, 100 x 999 + the first of each next group.
    #[test]
    fn a_merge_re_reads_each_group_after_its_mark() {
        let names: Vec<String> = (0..10).map(|i| format!("v{i}")).collect();
        let side = texts(&names.iter().map(|n| (n.as_str(), 100)).collect::<Vec<_>>());
        let r = replay_merge_join(&side, &side, INNER).expect("replayed");
        assert_eq!(
            r,
            MergeReplay {
                outer: 1000,
                inner: 99901,
                rows: 100000
            }
        );
    }

    /// A NULL key sorted last ends an inner join on the outer side; a
    /// LEFT join returns those rows NULL-extended. The inner side's `c` is
    /// read to end the last group. A private PostgreSQL 15.20 cluster, with
    /// hash joins and nested loops off, prints these Sorts' rows.
    #[test]
    fn an_outer_null_key_ends_an_inner_merge() {
        let outer = texts(&[("a", 2), ("b", 1), ("", 3)]);
        let inner = texts(&[("a", 1), ("b", 2), ("c", 1)]);
        let r = replay_merge_join(&outer, &inner, INNER).expect("replayed");
        assert_eq!(
            r,
            MergeReplay {
                outer: 4,
                inner: 5,
                rows: 4
            }
        );
        let left = MergeKind {
            fill_outer: true,
            ..INNER
        };
        let r = replay_merge_join(&outer, &inner, left).expect("replayed");
        assert_eq!(
            r,
            MergeReplay {
                outer: 6,
                inner: 5,
                rows: 7
            }
        );
    }

    /// An outer side of NULL keys alone never runs the inner side.
    #[test]
    fn an_inner_side_never_run_is_not_counted() {
        let outer = texts(&[("", 2)]);
        let inner = texts(&[("a", 1)]);
        assert_eq!(replay_merge_join(&outer, &inner, INNER), None);
    }
}
