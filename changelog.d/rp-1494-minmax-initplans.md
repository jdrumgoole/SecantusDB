### Rust PG server: EXPLAIN of a `min` or `max` reads the index's first row

`explain select min(a) from k where a > 5` over an indexed `a` now prints
what PostgreSQL 15 plans: a Result over an InitPlan per aggregate, each a
Limit of one row over the index scan in the aggregate's order, `a IS NOT
NULL` added to its Index Cond (`preprocess_minmax_aggregates`), priced
where it was an Aggregate at zero cost.

#### Fixed

- A plain aggregate whose every aggregate is a `min` or `max` of a column
  an index returns in order is planned as `build_minmax_path` and
  `create_minmaxagg_path` plan it: each distinct call an InitPlan (a
  repeated one shared), read forwards for a `min` and backwards for a
  `max`, priced as the cheapest index path for the fraction one row is of
  the scan's rows, the second copy of the relation named `k_1` (or from
  its alias), and numbered after an InitPlan the WHERE compares with.
  Where the plain Aggregate is cheaper, or a column no index holds, or a
  `count` beside them rules the InitPlans out, the plain Aggregate is
  priced over the cheapest scan.
- A WHERE's `col IS NULL` / `col IS NOT NULL` on an indexed column is an
  Index Cond of the index scan, as a B-tree searches for NULLs; it printed
  as a Filter.
- Fixes RP-1494 (`tests/backlog/test_rp_explain_costs.py::test_plan[a min of an indexed column reads the index's first row]`).
- Fixes RP-1786 (`tests/backlog/test_rp_explain_costs.py::test_plan[a null test on an indexed column is an index cond]`).
- Files RP-1787 (an Index Cond lists its column's quals in the Filter's
  cost order, not the WHERE's) and RP-1788 (an index declared DESC is read
  in the wrong direction; a `min` over one stays unpriced).
