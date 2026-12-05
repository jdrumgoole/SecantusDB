### Rust PG server: EXPLAIN ANALYZE runs a statement with a select-list scalar subquery

`explain (analyze) select a, (select 1) from e` answered 0A000 `SubLink is
not supported yet`. It now draws the subquery as its InitPlan, as EXPLAIN
without ANALYZE does, and runs the statement as written, its subquery
resolved as the statement run unexplained resolves it.

#### Fixed

- EXPLAIN ANALYZE of a SELECT whose select list holds an uncorrelated
  scalar subquery prints `InitPlan n (returns $m)` with its counts, or
  `(never executed)` where no row computed the select list (a filter that
  keeps nothing, `LIMIT 0`), as PostgreSQL 15.20 does. The statement runs
  with the subquery's value, so `select 1/(select 0) from e` is 22012.
- Fixes RP-1742 (`tests/backlog/test_rp_target_initplans.py::test_analyze_draws_a_select_list_initplan`).
  Files RP-2059: a qual's scalar subquery under EXPLAIN ANALYZE is still
  not drawn as an InitPlan, and refuses the statement when a row reaches
  it. RP-1743 now names a subquery with a WHERE among the shapes not drawn.
