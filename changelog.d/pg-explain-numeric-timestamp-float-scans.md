### EXPLAIN prices scans over numeric, timestamp and float8 columns

`secantusd-pg` prices a scan of an analysed table with a `numeric`,
`timestamp` or `float8` column as PostgreSQL 15.20 does, filtered or not:
`explain select * from m where c = 3`, `d > '2020-01-05'` and `f > 3` print
15.20's `cost=0.00..19.50` and its row counts where every cost was zero.

#### Fixed

- ANALYZE records statistics for `numeric`, `timestamp` and `timestamptz`
  columns (a timestamp read with its microsecond companion, a numeric's
  width as its packed datum), and the heap model sizes a numeric's row, so
  an analysed table with a numeric column is no longer unpriced.
- A comparison over one of these columns, stored as several arms (a
  numeric's narrow and wide forms, a timestamp's companion and infinities,
  a float8's NaN), is estimated as the one comparison PostgreSQL sees,
  `=`, `<>`, ranges, `IN`, `NOT IN`, `= ANY` and `<> ALL` included, with
  histogram positions read from the numbers (`convert_to_scalar`).
- A float8's statistic key now sorts as the numbers do, so a histogram over
  negative values is in PostgreSQL's order. Statistics a previous build
  recorded for a float column read back wrongly in `pg_stats` until the
  table is analysed again.
- A timestamp `IN` / `NOT IN` list carries the NULL guard `= ANY` already
  had, which marks it as one list rather than an `OR` (same rows).
- Joins to a float8 primary key and an `IN (subquery)` over a numeric
  column are priced.

Fixes RP-1416 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by a numeric equality], [a scan filtered by a timestamp range], [a scan filtered by a float8 range]); a join whose WHERE restricts such a key stays open.
Fixes RP-1785 (tests/backlog/test_rp_explain_costs.py::test_plan[a scan of an analysed table with a numeric column]).
Fixes RP-1492 (tests/backlog/test_rp_explain_costs.py::test_plan[a join to a float8 primary key is a priced hash join], [a join of a cast to a float8 primary key is a hash join], [a scan of a float8 primary key is priced]).
Fixes RP-411 in part (tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery over a numeric column is a priced hash semi join]).
Files RP-1969 (tests/backlog/test_rp_found_rp1416.py::test_pg_stats_has_a_row_for_timestamp_and_numeric_columns).
