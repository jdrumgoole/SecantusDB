### EXPLAIN draws a select list's subquery that reads a table, or holds one of its own, as its InitPlan

`secantusd-pg` answered `explain select (select max(a) from e)` and
`explain select (select (select 1))` with 0A000 `SubLink is not supported
yet`. It now draws each uncorrelated scalar subquery of the select list as
PostgreSQL 15 does: an InitPlan of the top node, its plan priced as its own
EXPLAIN prices it, and the top node charged for it.

#### Fixed

- A select-list subquery that reads a relation (an `Aggregate` over its
  scan, an index scan, a `Limit` over a `Sort`) is an `InitPlan n (returns
  $m)` with its plan and costs, where it was refused.
- A subquery holding a subquery of its own draws that one under it,
  numbered first (`InitPlan 2 (returns $1)` over a `Result` holding
  `InitPlan 1 (returns $0)`); the InitPlans after it, the WHERE's included,
  are numbered after both.
- A subquery whose WHERE folds to false draws its `Result` with
  `One-Time Filter: false` under the InitPlan.
- A relation the subquery scans that the query scans too is named `e_1`,
  after the query's own and the CTEs', and the subquery's Sort Keys are
  qualified.
- Fixes RP-1743 in part
  (`tests/backlog/test_rp_target_initplans.py::test_a_select_list_initplan_reading_a_table_or_holding_one`);
  a subquery in a write, a VALUES list or a UNION's arm stays open.
  Files RP-2060 (a correlated select-list subquery draws no SubPlan) and
  RP-2061 (an ORDER BY a scalar subquery sorts by it).
