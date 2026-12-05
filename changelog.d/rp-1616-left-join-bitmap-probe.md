### Rust PG server: a LEFT join into a non-unique index probes it by a bitmap

`EXPLAIN` of a LEFT join whose preserved side is cut to a few rows, into
a nullable side with a non-unique B-tree on the join key, printed a
priced `Hash Right Join` where PostgreSQL 15.20 loops over the preserved
side and probes the index once a row: `Nested Loop Left Join` over a
`Bitmap Heap Scan`, its `Recheck Cond` the ON as written, over a `Bitmap
Index Scan` whose `Index Cond` is the key against the outer row. The
nullable side's parameterized paths, an index scan and a bitmap heap scan,
are now weighed beside the hash and merge paths whenever its key has an
index, not only where the side already read one. The bitmap heap scan's
loop is drawn with its Bitmap Index Scan priced as `create_bitmap_subplan`
prints it, and under `VERBOSE` with each scan's `Output` and the
qualified `Recheck Cond` and `Index Cond`.

#### Fixed

- Fixes RP-1616 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing a repeated index by a bitmap]), with a regression scenario for an ON written key-first (tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing a repeated index by a bitmap from a reversed on]).
- Fixes RP-2036 (tests/backlog/test_rp_explain_costs.py::test_plan[verbose of a left join probing a repeated index by a bitmap]): `EXPLAIN VERBOSE` of that loop printed no Output lists and unqualified quals.
- Files RP-2034 (`EXPLAIN ANALYZE` of the loop prints no actuals below it) and RP-2035 (an inner join into a non-unique index stays a hash join where PostgreSQL probes it by a bitmap).
