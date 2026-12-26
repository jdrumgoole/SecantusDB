### An ORDER BY a scalar subquery is an InitPlan

`EXPLAIN select a from e order by (select 1)` drew a `Sort` with
`Sort Key: (( SELECT 1))` over the scan. PostgreSQL makes an ORDER BY key
that is not in the select list a hidden (resjunk) entry of it, so an
uncorrelated scalar or `EXISTS` subquery in the key becomes an InitPlan,
numbered after the select list's and before the WHERE clause's. The key is
then the InitPlan's parameter, a constant to the sort, so nothing is sorted
by it. The PostgreSQL server's `EXPLAIN` now draws the InitPlan, and a
`Sort` only by the other keys, or none.

The hidden entry of a constant key that is left out of the sort, such as
`order by 1 + 1` or `order by now()`, now counts in the scan's width and
prints in its `EXPLAIN (VERBOSE)` Output, as on PostgreSQL. A key such as
`(select true) and false` is no longer refused as a non-integer constant
in ORDER BY, and two InitPlans with the same text are no longer taken for
one.

#### Fixed

- Fixes RP-2061 (`tests/backlog/test_rp_target_initplans.py::test_an_order_by_a_scalar_subquery_is_an_initplan`,
  `tests/backlog/test_rp_order_by_initplan.py`).
