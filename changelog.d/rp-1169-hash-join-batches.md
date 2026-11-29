### Rust PG server: a hash table that outgrows `work_mem` returns its rows in PostgreSQL's order

When the rows hashed for a hash join pass `work_mem` x
`hash_mem_multiplier` while the table is being built, PostgreSQL doubles
the table's batch count (`ExecHashIncreaseNumBatches`). It walks its
memory chunks newest first, keeps the tuples that are still in the
current batch, and writes the rest to their batch's temporary file. A
row inserted later that falls outside the current batch goes straight to
its file. The probe side's rows outside batch 0 are written to batch
files too. Each later batch then reloads its inner file into an emptied
table, which can double the batches again, and reads its outer file in
turn. So a key's rows come out in an order that neither a single table
nor a table with grown buckets gives. The new `hash_batches` module
transcribes that machinery from PostgreSQL 15.20's `nodeHash.c` and
`nodeHashjoin.c`: chunk allocation, the bucket and batch doubling, the
batch files, and `ExecHashJoinNewBatch`'s rules for which batches it
skips. A chain of three tables now joins batch by batch, each batch's
probes against that batch's table. It replaces `hash_grown_order`, the
model of bucket growth alone.

#### Fixed

- `select x.c, y.c, z.c from t5 z left join (u1 x join t4 y on x.b = y.b)
  on z.b = x.a` (never analysed: 300, 1,000 and 3,000 rows) returns its
  110,681 rows in PostgreSQL 15.20's order, the whole result and not just
  its first rows. The pair's Hash ends at `Buckets: 262144 (originally
  16384)  Batches: 4 (originally 1)`. The same holds at `work_mem =
  '1MB'` (32 batches), for the inner join of the same chain, and over
  larger tables (196,139 rows).
- A hash table's buckets double only once the tuples inserted BEFORE the
  current one exceed them (`ntuples` in `ExecHashTableInsert`; a tuple
  joins `totalTuples` only once its insert returns). The bucket-growth
  models doubled one tuple early: 1,025 tuples into 1,024 buckets leave
  `Buckets: 1024` on PostgreSQL 15.20, as they now do here (the hash join
  order and `EXPLAIN ANALYZE`'s `Buckets` line, `join_analyze::build_hash`).
- Filed RP-1333: the FULL join of the same chain is planned differently
  (its pair is a Hash Join hashing `y`, where PostgreSQL uses a Merge
  Join), and the chain's FULL step carries no hashed-tuple layout, so its
  table is never split into batches.

Fixes RP-1169 (tests/backlog/test_rp_chain_order_large.py::test_a_hash_table_that_grows_batches_returns_a_keys_rows_in_postgres_order, tests/backlog/test_rp_chain_order_large.py::test_a_table_split_into_32_batches_returns_rows_in_postgres_order)
