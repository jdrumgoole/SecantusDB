### Rust PG server: EXPLAIN of a SELECT DISTINCT with no ORDER BY is a HashAggregate or a Unique over a Sort

`EXPLAIN` of a `SELECT DISTINCT` over one table with no `ORDER BY` drew an
unpriced `Unique` straight over the unsorted scan, which is no plan
PostgreSQL makes. It now weighs what `create_distinct_paths` offers -- a
HashAggregate over the cheapest scan, a Unique over a Sort of it, and a
Unique over each index scan already in the columns' order -- and draws the
one `add_path` keeps, priced, over a table with or without an index.

#### Fixed

- `explain select distinct b from s30` prints `HashAggregate
  (cost=1.38..1.48 rows=10 width=4)` with its `Group Key`, as PostgreSQL
  15 does; over a one-row table, the Unique over a Sort that PostgreSQL
  keeps; over an indexed table, the scan PostgreSQL chooses (an index
  range, a Bitmap Heap Scan), with a primary key named by its column.

Fixes RP-1542 (tests/backlog/test_rp_explain_costs.py::test_plan[a distinct of a bare column is a hashaggregate])

Files RP-2008 (a DISTINCT over an expression WHERE) and RP-2009 (a DISTINCT
of columns an index orders only in part), each with its gap test.
