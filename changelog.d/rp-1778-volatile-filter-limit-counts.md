### A WHERE stops at the LIMIT, and EXPLAIN ANALYZE counts a volatile Filter under one

`secantusd-pg` stops evaluating a per-row WHERE once a LIMIT straight over
the scan has its rows, as PostgreSQL's `ExecLimit` does, and EXPLAIN
ANALYZE prints a Seq Scan's counts under a Limit from the run itself, so
a Filter that calls a volatile function is counted as it answered.

#### Fixed

- `select a from e where 10 / (5 - a) > 0 limit 2` raised `division by
  zero` from a row behind the Limit; it now returns 1 and 2, as
  PostgreSQL 15.20 does. A volatile call in such a WHERE is made only for
  the rows read up to the Limit (`where nextval('q') > 0 limit 3` leaves
  `currval` at 3, not at the table's row count).
- `explain (analyze) select * from e where random() < 2 limit 4` printed
  the bare `Seq Scan on e`; it now prints `(actual rows=4 loops=1)` and,
  when the Filter rejected rows before the Limit had its own, `Rows
  Removed by Filter`, the counts the run kept rather than a second
  evaluation of the Filter.

Fixes RP-1778 (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a volatile filtered seq scan under a limit])
Fixes RP-2112 (tests/backlog/test_rp_found_rp1778.py::test_a_per_row_where_stops_at_the_limit)
