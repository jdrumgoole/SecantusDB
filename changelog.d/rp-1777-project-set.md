### EXPLAIN draws a select list's set-returning calls as a ProjectSet

`secantusd-pg` draws a set-returning call in the select list
(`select generate_series(1, 2) from e`) as PostgreSQL's ProjectSet over
the rows below it, and one with no FROM as a ProjectSet over a one-row
Result, as PostgreSQL 15.20 does.

#### Fixed

- `explain select generate_series(1,2) from e where a = 3` printed a
  `Nested Loop` over the Seq Scan and a `Function Scan on generate_series`
  (a `Subquery Scan on __srf0` over a `Values Scan` for `unnest(array[1,
  2])`). It now prints `ProjectSet` over the Seq Scan: one ProjectSet per
  nesting level (`generate_series(1, generate_series(1, 2))`), calls in
  lockstep in one, above an aggregate or window, under a Limit, and over
  a Sort by a column, which runs below it.
- `explain select generate_series(1,3)` printed a bare `Function Scan on
  generate_series`, and `select unnest(array[1,2])` a `Values Scan`. Both
  now print `ProjectSet` over `Result`, priced as PostgreSQL prices them
  (`ProjectSet  (cost=0.00..0.03 rows=3 width=4)`).
- Under ANALYZE, the Seq Scan below a ProjectSet now prints its own
  `actual rows` and its `Rows Removed by Filter`. A ProjectSet over a FROM
  is not priced yet, and a Limit above one leaves the scan uncounted
  (RP-2110); the Result above an expression of a call, a Sort Key on a
  call and a FROM-less WHERE's One-Time Filter are not drawn yet (RP-2111).

Fixes RP-1777 (tests/backlog/test_rp_explain_costs.py::test_plan[a target-list set-returning call is a project set])
