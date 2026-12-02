### EXPLAIN ANALYZE counts below a nested loop into a parameterized hash join

When `s LEFT JOIN (e JOIN k ON k.a = e.a) ON s.a = k.a` is drawn as
PostgreSQL draws it for one or two rows of `s` (a nested loop of `s` into
the pair, the pair a hash join over `k`'s index scan probed by `s.a`),
`EXPLAIN ANALYZE` printed `actual` counts on the top join only. Every node
below it now carries the counts PostgreSQL 15 prints. Each row of `s`
rescans the hash join, and because the parameter under its Hash changed,
the table is rebuilt for that row's key. Before building, the join reads
one row of `e` until it has seen one. When a loop's table is empty, that
row is all the loop reads of `e`. The Hash prints the largest of its
loops' tables.

#### Fixed

- `explain (analyze, costs off, timing off, summary off) select * from s2
  left join (e join k on k.a = e.a) on s2.a = k.a` printed a bare `Seq
  Scan`, `Hash Join`, `Hash` and `Index Scan` under its top. It now prints
  PostgreSQL 15.20's `Hash Join (actual rows=1 loops=2)`, `Seq Scan on e
  (actual rows=1000 loops=2)`, the `Hash (actual rows=1 loops=2)` with
  `Buckets: 1024  Batches: 1  Memory Usage: 9kB`, and `Index Scan using
  k_pkey on k (actual rows=1 loops=2)`.
- A key that finds nothing in `k` reads one row of `e` on the first loop
  and none afterwards (`Seq Scan on e (actual rows=500 loops=2)` when only
  the first key misses, `(actual rows=1 loops=1)` and `Memory Usage: 8kB`
  when every key misses), as on PostgreSQL 15.20.
- Fixes RP-978 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a nested loop into a parameterized hash join]`,
  with the regression scenarios `test_plan[analyze of a nested loop into a parameterized hash join that misses first]`
  and `test_plan[analyze of a nested loop into a parameterized hash join that never hashes]`).
  Still open under RP-978: the other plans its join search weighs but does
  not draw (a Merge Right Join over the pair in its key's order, a nested
  loop into a pair of index scans, a Materialize over the pair), ANALYZE's
  counts below a `Hash Left Join` that hashes the pair, and the WHERE, ON
  and nesting shapes it lists.
