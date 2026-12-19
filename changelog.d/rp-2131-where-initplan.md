### EXPLAIN draws a FROM-less or function scan's WHERE subquery as an InitPlan

`explain select 1 where 1 = (select 1)` answered 0A000 `SubLink is not
supported yet`, and `explain select * from generate_series(1,3) g where g =
(select 2)` printed `Filter: (g = ( SELECT 2))`. Each sublink of such a
WHERE is now an InitPlan, numbered after the select list's, and the
statement reads its parameter: `One-Time Filter: (1 = $0)` on the
`Result`, `Filter: (g = $0)` on the Function Scan, priced as PostgreSQL
prices them (the scan's estimate treats the parameter as a constant, as
`var_eq_non_const` and `scalarineqsel` do with no statistics). The WHERE's
constant conjuncts fold first, as `eval_const_expressions` folds them: a
true one goes, and a false or NULL one makes the qual `false` and its
subqueries are never planned. Under ANALYZE a FROM-less statement's
InitPlans run as PostgreSQL runs them: the WHERE's once, the select list's
only for a returned row. An EXISTS whose subquery `simplify_EXISTS_query`
keeps whole is planned as written, and a plain GROUP BY or a NULL LIMIT is
dropped from one it simplifies.

#### Fixed

- Fixes RP-2131's FROM-less and function scan shapes
  (`tests/backlog/test_rp_found_rp303.py::test_an_initplan_over_a_from_less_or_function_scan_is_drawn`,
  `::test_a_from_less_initplan_under_analyze`,
  `::test_an_exists_kept_whole_or_simplified_is_an_initplan`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[a from-less where's exists is a one-time filter]`,
  `::test_plan[an exists drops its group by]`). Still open: a function
  scan's under ANALYZE.
- Fixes RP-2141, found while working RP-2131: a FROM-less WHERE with a
  false or NULL constant beside a stable call printed no `One-Time Filter`
  (`tests/backlog/test_rp_found_rp303.py::test_a_false_conjunct_beside_a_stable_call_is_false`).
- Files RP-2137 (a FROM function answered at plan time prints no Filter and
  is priced at zeros), RP-2138 (a WHERE reading no column is the scan's
  Filter, not a gating `Result`), RP-2139 (a function scan is sorted by a
  column its WHERE equates with a constant) and RP-2140 (a FROM-less
  aggregate reads a `Subquery Scan on *one*`).
