### Rust PG server: EXPLAIN ANALYZE counts a class-constant join's scans

A join whose WHERE fixes its key to a constant (`e join k on e.a = k.a
where e.a = 3`) printed its Nested Loop's rows under EXPLAIN ANALYZE and
nothing below it. Its scans now print their rows, loops and `Rows Removed
by Filter` as PostgreSQL 15 does, whether sequential, through an index,
index-only (`Heap Fetches`) or a bitmap (`Heap Blocks`), behind a
Materialize or not, over the narrow path or joined rows, and under a Sort
or a plain Aggregate. A side the loop never reached prints `(never
executed)`. The counts come from the filters the plan was priced with, and
are printed only where they agree with the rows the join returned.

#### Fixed

- EXPLAIN ANALYZE of a class-constant join counts its scans.
  Fixes RP-1303 (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a class constant join])
- Such a join keeping a further equality says `Inner Unique: true` in the
  structured formats where the constant and that equality cover a unique
  index.
  Fixes RP-1574 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join's further equality is inner unique, json])

#### Added

- Filed, found while working RP-1303: RP-1571 (under ANALYZE, a
  class-constant join below a LIMIT or in a three-table chain is not
  drawn), RP-1572 (its index-only and bitmap scans are not counted over
  dead versions), RP-1573 (one beside an inequality of both tables stays a
  Hash Join).
