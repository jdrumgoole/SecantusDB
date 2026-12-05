### The Rust PostgreSQL server weighs index paths over a table never analysed

A table no `ANALYZE` has measured is planned as PostgreSQL plans it: its
index and bitmap paths priced from the planner's defaults beside the
sequential scan, so EXPLAIN draws, and the executor reads, the path
PostgreSQL would choose.

#### Fixed

- `explain select b from u where a < 20` over a 100-row table `u` (`a` its
  primary key) never analysed printed `Seq Scan on u`; it now prints
  PostgreSQL 15.20's `Bitmap Heap Scan on u (cost=7.43..22.72 rows=423
  width=32)` over `Bitmap Index Scan on u_pkey`. A join to such a table
  whose WHERE fixes its key (`... from w join u on w.a = u.a where w.a =
  3`) was an unpriced Hash Join and is now the priced Nested Loop over
  `Index Scan using u_pkey`. The scan's paths were weighed for a table
  never analysed only when it read an InitPlan.
- Fixes RP-1553 (`tests/backlog/test_rp_explain_costs.py::test_plan[a range over a never analysed table is a bitmap scan]`,
  `test_plan[a class constant join over never analysed tables]`).
