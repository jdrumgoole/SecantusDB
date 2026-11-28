### EXPLAIN ANALYZE counts a Hash Right Join probing with an inner join nested in a LEFT join

When `t LEFT JOIN (x JOIN y ON ..) ON ..` is drawn as PostgreSQL draws it,
with `t` hashed and the inner join probing it (a `Hash Right Join`),
`EXPLAIN ANALYZE` printed `actual` counts on the top join only. Every node
below it now carries the counts PostgreSQL 15 prints. The inner join is
counted as the join it is, a nested loop or a hash join, over its own
scans. Its rows then probe the hashed table on the LEFT join's key, and the
hashed table's NULL keys and unmatched rows are kept, as a RIGHT join keeps
them.

#### Fixed

- `explain (analyze, costs off, timing off, summary off) select * from s
  left join (e join k on e.a < k.a) on s.a = e.a and k.b = 'v3'` printed a
  bare `Nested Loop`, `Seq Scan` and `Hash` under its top. It now prints
  PostgreSQL 15.20's `Nested Loop (actual rows=49700 loops=1)` with `Rows
  Removed by Join Filter: 50300`, the `Materialize (actual rows=100
  loops=1000)` of `k`, and the `Hash` of `s` with `Buckets: 1024  Batches:
  1  Memory Usage: 10kB`.
- The same for a lower `Hash Join` as the probe side (`... left join (e
  join k on e.a = k.a) on s.a = e.a`). Its own Hash's memory counts only
  the columns the query reads of `k`: `47kB` for `select *`, `44kB` for
  `select s.a`.
- Fixes RP-978 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a hash right join over a nested loop]`,
  with the regression scenarios `test_plan[analyze of a hash right join over a hash join]`
  and `test_plan[analyze of a hash right join over a hash join reading only its key]`).
  Still open under RP-978: a LEFT join keyed on an indexed column of the
  inner join, where PostgreSQL also weighs a path parameterized by the
  preserved table, and ANALYZE's counts below a `Hash Left Join` that
  hashes the inner join.
