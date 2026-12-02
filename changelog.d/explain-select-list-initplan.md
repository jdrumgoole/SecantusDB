### Rust PG server: EXPLAIN draws a select list's scalar subquery as its InitPlan

`explain select (select 1)` was refused with 0A000 `SubLink is not
supported yet`, and `explain select a, (select 1) from e` printed the scan
alone, unpriced. EXPLAIN now plans each uncorrelated scalar subquery of the
select list as PostgreSQL's `SS_process_sublinks` does: an `InitPlan n
(returns $m)` on the plan's top node, numbered ahead of the WHERE's
InitPlans (`Filter: (b = $1)` after a select list's `$0`) and after a CTE's
plan, its cost added to the top node's startup and total cost
(`SS_charge_for_initplans`). The statement is planned with the InitPlan's
output parameter where the subquery was: a value of the subquery's type
and width that costs nothing to read and is never folded, so `select a +
(select 1) from e` is PostgreSQL's `Seq Scan on e  (cost=0.01..17.51
rows=1000 width=4)`. A Sort Key or Group Key beside one is prefixed, as the
InitPlan's range table entry makes PostgreSQL prefix it, and the subquery
is found inside an expression, in a UNION ALL's arm and above a FROM
subquery that is pulled up.

#### Fixed

- EXPLAIN of a SELECT with an uncorrelated scalar subquery in its select
  list draws and charges its InitPlan, with or without a FROM.
  Fixes RP-1332 (tests/backlog/test_rp_cte_scan.py::test_a_select_list_scalar_subquery_is_an_initplan, tests/backlog/test_rp_target_initplans.py::test_a_select_list_initplan_is_numbered_and_charged)

#### Known gaps

- EXPLAIN ANALYZE of such a statement is still refused (RP-1742), as is
  EXPLAIN of a subquery that reads a table, holds a subquery of its own, or
  sits in a write, a VALUES list or a UNION's arm (RP-1743). EXPLAIN
  VERBOSE over an InitPlan leaves the columns unprefixed and the InitPlan
  without its Output (RP-1744).
- A constant in the select list, which an InitPlan's output now plans as,
  shows gaps of its own: a `Subquery Scan on __grp` over an aggregate
  (RP-1745), no semi join for an EXISTS or IN (RP-1746), a Sort for an
  ORDER BY of it (RP-1747), a view not pulled up (RP-1750) and four
  unpriced plans (RP-1751). `SELECT ... FOR UPDATE` draws no LockRows
  (RP-1748), and a UNION ALL's second scan of one table is not numbered
  (RP-1749).
