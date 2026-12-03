### Rust PG server: EXPLAIN prices a join side read through a bitmap scan

`EXPLAIN` of a two-table join whose WHERE restricts one side through an
index printed that side's Bitmap Heap Scan as an unpriced Seq Scan, and
the whole join at zero cost. PostgreSQL 15.20 reads the side through the
index: one Bitmap Index Scan, or a BitmapOr of one per `OR` arm. With an
index on `i.b`, `explain select * from e join i on e.a = i.a where (i.b =
'v1' or i.b = 'v2')` now prints PostgreSQL's `Hash Join
(cost=20.27..40.92 rows=190 width=14)` over its hashed `Bitmap Heap Scan
on i`, the `OR` as the heap's `Recheck Cond` and each arm as its Bitmap
Index Scan's `Index Cond`.

#### Fixed

- A two-table join's side whose cheapest path is a Bitmap Heap Scan,
  over one index or over a BitmapOr, is priced as that scan and drawn as
  PostgreSQL draws it. The planner now gives EXPLAIN the arms of each
  `OR` that filters one side of a join, so the side's Bitmap Index Scans
  print their conditions, as a scan of one table did already.
  Fixes RP-1413
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a hash join side read through a bitmap or]`).
  Fixes RP-1951
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a hash join side read through a bitmap]`).
