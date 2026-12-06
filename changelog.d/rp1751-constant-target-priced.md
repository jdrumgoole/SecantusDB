### Rust PG server: EXPLAIN prices a plan with a constant in its select list

`secantusd-pg` printed `cost=0.00..0.00 rows=0 width=0` on every node of a
Limit, a DISTINCT, a `generate_series` scan or a join whose select list held
a constant or an InitPlan's output. These plans are now priced as PostgreSQL
15 prices them.

#### Fixed

- A LIMIT over one table's scan prices a select list with an entry that
  reads no column: a constant, an InitPlan's output, or an operator over
  them, evaluated for every row the scan returns. That includes `order by`
  a constant column, whose Sort was already dropped.
- A SELECT DISTINCT of constants alone is a Unique of no columns over the
  cheapest path, returning one row: every DISTINCT pathkey is redundant.
- A `generate_series` Function Scan prices a select list of constants
  beside its column.
- A literal's cast (`1::int4`) is folded to a constant, as
  `eval_const_expressions` folds it. A join's select list prices it, and an
  InitPlan's output too, so the IN over a unique inner side (RP-1746) is
  priced and hashes the side PostgreSQL hashes.
- Fixes RP-1751 (`tests/backlog/test_rp_target_initplans.py::test_a_plan_with_a_constant_target_is_priced`)
  and RP-2097 (`tests/backlog/test_rp_target_initplans.py::test_an_operator_over_an_initplan_under_a_limit_is_priced`).
  Files RP-2098: `select distinct a, 1` is drawn as an unpriced Unique where
  PostgreSQL hashes it.
