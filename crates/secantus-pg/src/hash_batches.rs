//! The order a hash join's rows come out in, as PostgreSQL 15's executor
//! makes them (RP-1114, RP-1169): a transcription of the serial hash
//! table of `nodeHash.c` and the batch loop of `nodeHashjoin.c`.
//!
//! The hashed (inner) side is inserted tuple by tuple
//! (`ExecHashTableInsert`): each into a dense-allocation chunk
//! (`dense_alloc`) and pushed onto the head of its bucket's chain. While
//! the table has one batch, the optimal bucket count doubles past one
//! tuple a bucket (`NTUP_PER_BUCKET`), and the build's end rebuilds the
//! chains at it (`ExecHashIncreaseNumBuckets`). When the tuples and the
//! bucket array pass `hash_mem` the batches double
//! (`ExecHashIncreaseNumBatches`): the buckets take the optimal count, the
//! chunks are walked newest first, and each tuple still of the current
//! batch is copied into a new chunk and pushed again, the others written to
//! their batch's file in that order. A tuple inserted later whose batch is
//! not the current one goes straight to its file.
//!
//! The probe side's rows are read in order: a row of batch 0 is probed at
//! once, any other written to its batch's outer file. Each later batch
//! (`ExecHashJoinNewBatch`, which skips a batch neither side needs) reloads
//! its inner file into an emptied table -- which may double the batches
//! again -- and reads its outer file, writing on any row whose batch moved.
//!
//! What comes out is, per batch processed, the outer rows it probed in
//! order and its table's rows in `ExecScanHashTableForUnmatched`'s order
//! (bucket by bucket, each chain from its head). A probe's matches follow
//! its chain, which keeps that order for any one key, and a right or full
//! join's unmatched rows come out in it after the batch's probes.
//!
//! Not modelled: the skew table, which a table planned as one batch never
//! builds (`ExecHashTableCreate` builds it only for several), and a parallel
//! hash.

use bson::{Bson, Document};

use crate::TupleCol;

/// `HASH_CHUNK_SIZE`.
const HASH_CHUNK_SIZE: usize = 32 * 1024;
/// `HASH_CHUNK_THRESHOLD`: a larger tuple gets a chunk of its own.
const HASH_CHUNK_THRESHOLD: usize = HASH_CHUNK_SIZE / 4;
/// `HJTUPLE_OVERHEAD`: `MAXALIGN(sizeof(HashJoinTupleData))`.
const HJTUPLE_OVERHEAD: usize = 16;
/// `sizeof(HashJoinTuple)`, a bucket's pointer.
const BUCKET_POINTER: usize = 8;
/// `MaxAllocSize`.
const MAX_ALLOC: usize = 0x3fff_ffff;

fn maxalign(n: usize) -> usize {
    n.div_ceil(8) * 8
}

/// A hashed tuple: its row, its hash value and `HJTUPLE_OVERHEAD + t_len`.
struct Tuple {
    row: usize,
    hash: u32,
    size: usize,
}

/// A `HashMemoryChunk`: its tuples in allocation order.
struct Chunk {
    maxlen: usize,
    used: usize,
    tuples: Vec<usize>,
}

/// A serial `HashJoinTableData`, as far as the order of its rows depends
/// on it.
struct Table {
    tuples: Vec<Tuple>,
    nbuckets: usize,
    log2_nbuckets: u32,
    nbuckets_optimal: usize,
    log2_nbuckets_optimal: u32,
    nbuckets_original: usize,
    nbatch: usize,
    nbatch_original: usize,
    nbatch_outstart: usize,
    curbatch: usize,
    grow_enabled: bool,
    total_tuples: usize,
    space_used: usize,
    space_allowed: usize,
    /// The chunk list, its head LAST.
    chunks: Vec<Chunk>,
    /// Each bucket's chain, its head LAST.
    buckets: Vec<Vec<usize>>,
    /// The batch files, each in the order written: tuple ids inner, row
    /// indices outer.
    inner_files: Vec<Vec<usize>>,
    outer_files: Vec<Vec<usize>>,
}

impl Table {
    /// `ExecHashGetBucketAndBatch`.
    fn bucket_and_batch(&self, hash: u32) -> (usize, usize) {
        let bucket = hash as usize & (self.nbuckets - 1);
        let batch = if self.nbatch > 1 {
            hash.rotate_right(self.log2_nbuckets) as usize & (self.nbatch - 1)
        } else {
            0
        };
        (bucket, batch)
    }

    /// `dense_alloc`: the chunk tuple `id` is copied into.
    fn dense_alloc(&mut self, id: usize) {
        let size = maxalign(self.tuples[id].size);
        if size > HASH_CHUNK_THRESHOLD {
            // A chunk of its own, put behind the current one so its space
            // is not lost.
            let chunk = Chunk {
                maxlen: size,
                used: size,
                tuples: vec![id],
            };
            match self.chunks.len() {
                0 => self.chunks.push(chunk),
                n => self.chunks.insert(n - 1, chunk),
            }
            return;
        }
        match self.chunks.last_mut() {
            Some(head) if head.maxlen - head.used >= size => {
                head.used += size;
                head.tuples.push(id);
            }
            _ => self.chunks.push(Chunk {
                maxlen: HASH_CHUNK_SIZE,
                used: size,
                tuples: vec![id],
            }),
        }
    }

    /// `ExecHashTableInsert`.
    fn insert(&mut self, id: usize) {
        let (bucket, batch) = self.bucket_and_batch(self.tuples[id].hash);
        if batch != self.curbatch {
            self.inner_files[batch].push(id);
            return;
        }
        // The tuples inserted before this one (`totalTuples` counts it only
        // once the insert returns; no skew tuples).
        let ntuples = self.total_tuples;
        self.dense_alloc(id);
        self.buckets[bucket].push(id);
        if self.nbatch == 1
            && ntuples > self.nbuckets_optimal
            && self.nbuckets_optimal <= i32::MAX as usize / 2
            && self.nbuckets_optimal * 2 <= MAX_ALLOC / BUCKET_POINTER
        {
            self.nbuckets_optimal *= 2;
            self.log2_nbuckets_optimal += 1;
        }
        self.space_used += self.tuples[id].size;
        if self.space_used + self.nbuckets_optimal * BUCKET_POINTER > self.space_allowed {
            self.increase_num_batches();
        }
    }

    /// `ExecHashIncreaseNumBatches`.
    fn increase_num_batches(&mut self) {
        if !self.grow_enabled || self.nbatch > (i32::MAX as usize / 2).min(MAX_ALLOC / 16) {
            return;
        }
        self.nbatch *= 2;
        self.inner_files.resize_with(self.nbatch, Vec::new);
        self.outer_files.resize_with(self.nbatch, Vec::new);
        if self.nbuckets_optimal != self.nbuckets {
            self.nbuckets = self.nbuckets_optimal;
            self.log2_nbuckets = self.log2_nbuckets_optimal;
        }
        self.buckets = vec![Vec::new(); self.nbuckets];
        let old = std::mem::take(&mut self.chunks);
        let (mut ninmemory, mut nfreed) = (0usize, 0usize);
        for chunk in old.into_iter().rev() {
            for id in chunk.tuples {
                ninmemory += 1;
                let (bucket, batch) = self.bucket_and_batch(self.tuples[id].hash);
                if batch == self.curbatch {
                    self.dense_alloc(id);
                    self.buckets[bucket].push(id);
                } else {
                    self.inner_files[batch].push(id);
                    self.space_used -= self.tuples[id].size;
                    nfreed += 1;
                }
            }
        }
        if nfreed == 0 || nfreed == ninmemory {
            self.grow_enabled = false;
        }
    }

    /// `ExecHashIncreaseNumBuckets`, at the first build's end.
    fn increase_num_buckets(&mut self) {
        if self.nbuckets >= self.nbuckets_optimal {
            return;
        }
        self.nbuckets = self.nbuckets_optimal;
        self.log2_nbuckets = self.log2_nbuckets_optimal;
        self.buckets = vec![Vec::new(); self.nbuckets];
        for c in (0..self.chunks.len()).rev() {
            for k in 0..self.chunks[c].tuples.len() {
                let id = self.chunks[c].tuples[k];
                let (bucket, _) = self.bucket_and_batch(self.tuples[id].hash);
                self.buckets[bucket].push(id);
            }
        }
    }

    /// `ExecHashTableReset`.
    fn reset(&mut self) {
        self.buckets = vec![Vec::new(); self.nbuckets];
        self.space_used = 0;
        self.chunks.clear();
    }

    /// The table's rows, bucket by bucket, each chain from its head.
    fn order(&self) -> Vec<usize> {
        self.buckets
            .iter()
            .flat_map(|chain| chain.iter().rev().map(|&id| self.tuples[id].row))
            .collect()
    }

    /// `ExecHashJoinNewBatch`: the next batch to process, its table
    /// reloaded; `false` when none is left.
    fn new_batch(&mut self, fill_outer: bool, fill_inner: bool) -> bool {
        let nbatch = self.nbatch;
        let mut cur = self.curbatch + 1;
        while cur < nbatch && (self.outer_files[cur].is_empty() || self.inner_files[cur].is_empty())
        {
            let (outer, inner) = (
                !self.outer_files[cur].is_empty(),
                !self.inner_files[cur].is_empty(),
            );
            if (outer && fill_outer)
                || (inner && fill_inner)
                || (inner && nbatch != self.nbatch_original)
                || (outer && nbatch != self.nbatch_outstart)
            {
                break;
            }
            self.inner_files[cur].clear();
            self.outer_files[cur].clear();
            cur += 1;
        }
        if cur >= nbatch {
            return false;
        }
        self.curbatch = cur;
        self.reset();
        for id in std::mem::take(&mut self.inner_files[cur]) {
            self.insert(id);
        }
        true
    }
}

/// The hash table's sizing, as `ExecChooseHashTableSize` left it and as
/// the build grew it, for EXPLAIN ANALYZE's `Buckets` / `Batches`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HashSizes {
    pub(crate) nbuckets: usize,
    pub(crate) nbuckets_original: usize,
    pub(crate) nbatch: usize,
    pub(crate) nbatch_original: usize,
}

/// One batch a hash join processed: its outer rows in the order it probed
/// them, and its table's rows in the table's order (indices into the two
/// sides' rows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub(crate) outer: Vec<usize>,
    pub(crate) inner: Vec<usize>,
}

/// A hash join's hashed side, built as batch 0's table.
pub(crate) struct HashBuild {
    table: Table,
    /// The rows never inserted: a NULL key a join that does not keep the
    /// inner side's rows drops.
    pub(crate) dropped: Vec<usize>,
}

/// Each column's layout in a hashed tuple, and the hashed side's planned
/// size: what [`build`] needs to size the table.
pub(crate) struct HashSpec<'a> {
    pub(crate) key: &'a str,
    pub(crate) ty: &'a str,
    /// A join on several clauses: each further key and its type, in
    /// clause order.
    pub(crate) more: &'a [(String, String)],
    pub(crate) cols: &'a [(String, TupleCol)],
    /// `HJ_FILL_INNER`: a NULL key is hashed (as 0) rather than dropped.
    pub(crate) keep_nulls: bool,
    /// The initial `(nbuckets, nbatch)` (`ExecChooseHashTableSize`).
    pub(crate) nbuckets: usize,
    pub(crate) nbatch: usize,
    /// `hash_mem` in bytes (`get_hash_memory_limit`).
    pub(crate) space_allowed: usize,
}

/// A single key's hash value (`ExecHashGetHashValue`): a NULL hashes as 0
/// where it is kept; `None` for a type whose hash is not modelled, and
/// `Some(None)` for a NULL that is not kept.
fn key_hash(row: &Document, key: &str, ty: &str, keep_nulls: bool) -> Option<Option<u32>> {
    match row.get(key).unwrap_or(&Bson::Null) {
        Bson::Null if keep_nulls => Some(Some(0)),
        Bson::Null => Some(None),
        v => secantus_pgplan::joincost::hash_value(v, ty).map(Some),
    }
}

/// Build batch 0's table from the hashed side's `rows` in the order they
/// arrive (`MultiExecPrivateHash`). `None` when a key's hash or a tuple's
/// size is not modelled (`crate::tuple_data_size`), or the plan starts
/// with several batches (whose skew table is not modelled).
pub(crate) fn build(rows: &[Document], spec: &HashSpec<'_>) -> Option<HashBuild> {
    if spec.nbatch != 1 || !spec.nbuckets.is_power_of_two() {
        return None;
    }
    let mut tuples = Vec::with_capacity(rows.len());
    let mut dropped = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(mut hash) = key_hash(row, spec.key, spec.ty, spec.keep_nulls)? else {
            dropped.push(i);
            continue;
        };
        // `ExecHashGetHashValue`: the value so far rotated left a bit
        // before each key's is XORed in (a kept NULL adding nothing).
        let mut null = false;
        for (key, ty) in spec.more {
            match key_hash(row, key, ty, spec.keep_nulls)? {
                Some(h) => hash = hash.rotate_left(1) ^ h,
                None => null = true,
            }
        }
        if null {
            dropped.push(i);
            continue;
        }
        let (nulls, data) = crate::tuple_data_size(row, spec.cols)?;
        // `heap_form_minimal_tuple`: the header and its null bitmap,
        // maxaligned, then the data.
        let bitmap = if nulls > 0 {
            spec.cols.len().div_ceil(8)
        } else {
            0
        };
        let t_len = maxalign(15 + bitmap) + data;
        tuples.push(Tuple {
            row: i,
            hash,
            size: HJTUPLE_OVERHEAD + t_len,
        });
    }
    let log2 = spec.nbuckets.trailing_zeros();
    let mut table = Table {
        tuples,
        nbuckets: spec.nbuckets,
        log2_nbuckets: log2,
        nbuckets_optimal: spec.nbuckets,
        log2_nbuckets_optimal: log2,
        nbuckets_original: spec.nbuckets,
        nbatch: 1,
        nbatch_original: 1,
        nbatch_outstart: 1,
        curbatch: 0,
        grow_enabled: true,
        total_tuples: 0,
        space_used: 0,
        space_allowed: spec.space_allowed,
        chunks: Vec::new(),
        buckets: vec![Vec::new(); spec.nbuckets],
        inner_files: vec![Vec::new()],
        outer_files: vec![Vec::new()],
    };
    for id in 0..table.tuples.len() {
        table.insert(id);
        table.total_tuples += 1;
    }
    if table.nbuckets != table.nbuckets_optimal {
        table.increase_num_buckets();
    }
    table.nbatch_outstart = table.nbatch;
    Some(HashBuild { table, dropped })
}

impl HashBuild {
    /// The table's sizes once the first batch is built.
    pub(crate) fn sizes(&self) -> HashSizes {
        HashSizes {
            nbuckets: self.table.nbuckets,
            nbuckets_original: self.table.nbuckets_original,
            nbatch: self.table.nbatch,
            nbatch_original: self.table.nbatch_original,
        }
    }

    /// Batch 0's table order, the dropped rows after it: the hashed side's
    /// rows as a one-batch table leaves them.
    pub(crate) fn table_order(&self) -> Vec<usize> {
        let mut out = self.table.order();
        out.extend(&self.dropped);
        out
    }

    /// Probe with the outer side's `rows`, `key` of type `ty`, in the order
    /// they arrive, and run every later batch: the batches processed, in
    /// order. `fill_outer` / `fill_inner` are a LEFT / RIGHT join's
    /// (both for FULL). An outer row whose NULL key a join that does not
    /// keep it discards is in no batch. `None` when an outer key's hash is
    /// not modelled.
    pub(crate) fn probe(
        mut self,
        rows: &[Document],
        key: &str,
        ty: &str,
        fill_outer: bool,
        fill_inner: bool,
    ) -> Option<Vec<Batch>> {
        let t = &mut self.table;
        let mut hashes = vec![0u32; rows.len()];
        let mut first = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let Some(hash) = key_hash(row, key, ty, fill_outer)? else {
                continue;
            };
            hashes[i] = hash;
            let (_, batch) = t.bucket_and_batch(hash);
            if batch == 0 {
                first.push(i);
            } else {
                t.outer_files[batch].push(i);
            }
        }
        let mut out = vec![Batch {
            outer: first,
            inner: t.order(),
        }];
        while t.new_batch(fill_outer, fill_inner) {
            let cur = t.curbatch;
            let mut probed = Vec::new();
            for i in std::mem::take(&mut t.outer_files[cur]) {
                let (_, batch) = t.bucket_and_batch(hashes[i]);
                if batch == cur {
                    probed.push(i);
                } else {
                    t.outer_files[batch].push(i);
                }
            }
            out.push(Batch {
                outer: probed,
                inner: t.order(),
            });
        }
        Some(out)
    }
}

impl crate::PgHandler {
    /// `get_hash_memory_limit`: `work_mem` x `hash_mem_multiplier`, in
    /// bytes.
    pub(crate) fn hash_mem_bytes(&self) -> usize {
        let multiplier = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("hash_mem_multiplier")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(2.0);
        let work_mem = self.kb_setting("work_mem", 4096) as f64 * 1024.0;
        (work_mem * multiplier).min(usize::MAX as f64 / 2.0) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn spec<'a>(cols: &'a [(String, TupleCol)], nbuckets: usize, mem: usize) -> HashSpec<'a> {
        HashSpec {
            key: "k",
            ty: "int4",
            more: &[],
            cols,
            keep_nulls: false,
            nbuckets,
            nbatch: 1,
            space_allowed: mem,
        }
    }

    fn int_cols() -> Vec<(String, TupleCol)> {
        vec![("k".to_string(), TupleCol::Fixed { len: 4, align: 4 })]
    }

    /// `ntuples` counts the tuples inserted before this one: 1,025 tuples
    /// into 1,024 buckets do not grow them, 1,026 do.
    #[test]
    fn the_buckets_double_past_one_tuple_a_bucket() {
        let cols = int_cols();
        for (n, want) in [(1024, 1024), (1025, 1024), (1026, 2048)] {
            let rows: Vec<Document> = (0..n).map(|i| doc! {"k": i}).collect();
            let b = build(&rows, &spec(&cols, 1024, 4 << 20)).unwrap();
            assert_eq!(b.sizes().nbuckets, want, "{n} tuples");
            assert_eq!(b.sizes().nbatch, 1);
        }
    }

    /// Past `hash_mem` the batches double; every row is in exactly one
    /// batch, and each key's rows in one.
    #[test]
    fn a_table_past_hash_mem_splits_into_batches() {
        let cols = int_cols();
        let rows: Vec<Document> = (0..20_000).map(|i| doc! {"k": i % 5000}).collect();
        // Each tuple is 16 + 16 + 4 = 36 bytes: 20,000 are 720 kB.
        let b = build(&rows, &spec(&cols, 1024, 256 * 1024)).unwrap();
        let sizes = b.sizes();
        assert!(sizes.nbatch >= 4, "{sizes:?}");
        assert_eq!(sizes.nbatch_original, 1);
        let outer: Vec<Document> = (0..5000).map(|i| doc! {"k": i}).collect();
        let batches = b.probe(&outer, "k", "int4", false, false).unwrap();
        let mut inner_seen = vec![0; rows.len()];
        let mut outer_seen = vec![0; outer.len()];
        let mut batch_of_key = std::collections::HashMap::new();
        for (n, batch) in batches.iter().enumerate() {
            for &i in &batch.inner {
                inner_seen[i] += 1;
                let k = rows[i].get_i32("k").unwrap();
                assert_eq!(*batch_of_key.entry(k).or_insert(n), n);
            }
            for &i in &batch.outer {
                outer_seen[i] += 1;
                let k = outer[i].get_i32("k").unwrap();
                assert_eq!(batch_of_key.get(&k), Some(&n), "key {k}");
            }
        }
        assert!(inner_seen.iter().all(|&c| c == 1));
        assert!(outer_seen.iter().all(|&c| c == 1));
    }

    /// A table hashed on two keys: each row's hash is its first key's
    /// rotated left a bit, XORed with its second's, and a NULL second key
    /// is kept (adding nothing) or drops the row (RP-1335).
    #[test]
    fn a_second_key_is_combined_into_the_hash() {
        let cols = vec![
            ("k".to_string(), TupleCol::Fixed { len: 4, align: 4 }),
            ("j".to_string(), TupleCol::Fixed { len: 4, align: 4 }),
        ];
        let more = vec![("j".to_string(), "int4".to_string())];
        let rows = vec![doc! {"k": 1, "j": 2}, doc! {"k": 3, "j": Bson::Null}];
        let hash = |v: i32| secantus_pgplan::joincost::hash_value(&Bson::Int32(v), "int4").unwrap();
        for keep_nulls in [true, false] {
            let s = HashSpec {
                more: &more,
                keep_nulls,
                ..spec(&cols, 1024, 4 << 20)
            };
            let b = build(&rows, &s).unwrap();
            assert_eq!(b.table.tuples[0].hash, hash(1).rotate_left(1) ^ hash(2));
            if keep_nulls {
                assert_eq!(b.table.tuples[1].hash, hash(3).rotate_left(1));
                assert!(b.dropped.is_empty());
            } else {
                assert_eq!(b.dropped, vec![1]);
            }
        }
    }

    /// A LEFT join's NULL outer key hashes as 0 and is probed in batch 0;
    /// an inner join's is in no batch.
    #[test]
    fn a_null_outer_key_is_batch_zero_or_none() {
        let cols = int_cols();
        let rows: Vec<Document> = (0..10).map(|i| doc! {"k": i}).collect();
        let outer = vec![doc! {"k": Bson::Null}, doc! {"k": 3}];
        let left = build(&rows, &spec(&cols, 1024, 4 << 20))
            .unwrap()
            .probe(&outer, "k", "int4", true, false)
            .unwrap();
        assert_eq!(left[0].outer, vec![0, 1]);
        let inner = build(&rows, &spec(&cols, 1024, 4 << 20))
            .unwrap()
            .probe(&outer, "k", "int4", false, false)
            .unwrap();
        assert_eq!(inner[0].outer, vec![1]);
    }
}
