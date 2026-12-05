### EXPLAIN ANALYZE counts a class-constant join's index scans over dead row versions

The Rust PostgreSQL server's EXPLAIN ANALYZE of a join whose key a WHERE
constant fixes (`select e.b from e join k on e.a = k.a where e.a = 3`)
now counts its Index Only Scan's `Heap Fetches`, and its bitmap scan's
blocks, over a table that holds dead row versions. Before, those scans
printed bare. The join's index scans also mark the dead entries they meet,
as PostgreSQL 15.20's do, so the next scan reads no more of them.

#### Fixed

- A class-constant join's Index Only Scan or Bitmap Heap Scan over a
  table with an updated, deleted or moved row printed no counts. The
  counts now come from the index's page model, taken before the join runs.
- A class-constant join (a plain SELECT, an EXPLAIN ANALYZE, an aggregate
  over it, a comma join or a chain of three tables or more) marked none of
  the dead entries its Index Scan or Index Only Scan met
  (`kill_prior_tuple`, `_bt_killitems`). A later index-only scan of the
  same key then fetched the dead version again: `Heap Fetches: 2` where
  PostgreSQL prints 1. An inner scan the Nested Loop never ran marks
  nothing, as in PostgreSQL.
- Fixes RP-1572 (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a class constant join over a dead version]`,
  `tests/backlog/test_rp_explain_costs.py::test_a_class_constant_join_marks_the_dead_entries_it_meets`).
  Files RP-2020: a parameterized Nested Loop's inner index scan
  (`Index Cond: (a = e.a)`) still marks nothing.
