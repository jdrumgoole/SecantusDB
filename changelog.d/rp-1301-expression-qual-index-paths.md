### Rust PG server: EXPLAIN weighs index paths beside an expression filter

A scan whose WHERE holds an expression comparison (`length(b) > 1`, `a %
2 = 1`) beside a plain one is now the path PostgreSQL 15 keeps: an Index
Scan, an Index Only Scan, a Bitmap Heap Scan or the sequential scan, each
filtering the rows it fetches by the expression and priced so. Before, an
index on the filtered table left the plan unpriced, often as a Seq Scan.
The same holds for a side of a two-table join whose WHERE fixes the join
key: `select e.b, k.b from e join k on e.a = k.a where e.a = 3 and
length(k.b) > 1` was an unpriced Hash Join and is PostgreSQL's Nested
Loop over `Index Scan using k_pkey`.

A table with an index on an expression, or a partial index, still
declines, as either could match the comparison itself.

#### Fixed

- EXPLAIN of a join a class constant fixes, beside an expression
  comparison on the indexed side.
  Fixes RP-1301 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join beside an expression qual on the indexed side])
- EXPLAIN of one table's range beside an expression comparison.
  Fixes RP-1545 (tests/backlog/test_rp_explain_costs.py::test_plan[a range beside an expression filter reads the index])
- EXPLAIN of one table's key equality beside an expression comparison
  printed the Index Scan with every cost zero.
  Fixes RP-1554 (tests/backlog/test_rp_explain_costs.py::test_plan[an equality beside an expression filter is priced])
- A bitmap heap scan's cost is summed, and its multiply-adds fused, in
  `cost_bitmap_heap_scan`'s order, so a total on a rounding boundary
  prints as PostgreSQL's (16.01, not 16.00).
  Fixes RP-1555 (tests/backlog/test_rp_explain_costs.py::test_plan[a bitmap scan beside an expression filter rounds its total])

#### Added

- Filed, found while working RP-1301: RP-1551 (an expression filter beside
  an index range under a Sort, a LIMIT or an Aggregate), RP-1552 (a
  class-constant join with a further equality beside an expression qual),
  RP-1553 (a never-analysed table's filtered scan is never an index path).
