### Rust PG server: a two-table hash join whose table outgrows its buckets returns its rows in PostgreSQL's order

A hash join sizes its table from the planner's estimate of the hashed side.
When the rows outnumber the buckets, PostgreSQL doubles the bucket count and,
at the end of the build, rebuilds every chain by walking its memory chunks
newest first, so the order of the table's rows depends on the size of each
stored tuple. A right or full join returns the hashed rows nothing matched in
that order. `select x.c, z.c from u1 x left join t5 z on z.b = x.a` over
3,000-row tables never analysed is such a join (`Buckets: 4096 (originally
2048)`), and the server returned its rows grouped by `x` as written instead.

A join of two tables now builds the same table the three-table chain already
did: the hashed table's target list lays out each tuple, the chunks are filled
as `dense_alloc` fills them, and the rebuilt chains give the order. That covers
a LEFT join planned as a Hash Right Join, on one equality or several, and a
Hash Full Join, including one whose WHERE is a filter above the join.

#### Fixed

- `secantus-pg`: `narrow_hash_grown_order` and `hash_grown_table_order` put a
  grown hash table's rows in its rebuilt chains' order for a two-table hash
  right or full join; `hash_batches::HashSpec` takes a join's further keys,
  combined as `ExecHashGetHashValue` combines them.

Fixes RP-1335 (tests/backlog/test_rp_chain_order_large.py::test_a_two_table_hash_right_join_over_a_grown_table_returns_rows_in_postgres_order).

Filed RP-1757: EXPLAIN of a LEFT join on two equalities over never analysed
tables is unpriced and drawn as written.
