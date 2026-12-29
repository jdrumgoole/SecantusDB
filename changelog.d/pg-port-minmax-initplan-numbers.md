### EXPLAIN numbers a min/max subquery's InitPlans as PostgreSQL does

A scalar subquery that reads a `min` or a `max` through an index, such as
`select a, (select max(a) from k) from e`, is an InitPlan that holds the
aggregate's own InitPlan. PostgreSQL plans the inner one first, so it is
`InitPlan 1 (returns $0)` and the outer one `InitPlan 2 (returns $1)`, and
every InitPlan after them moves up. The PostgreSQL server's `EXPLAIN`
numbered both `InitPlan 1`, and the later ones and the Params a WHERE or a
select list reads one too low. They are now numbered as PostgreSQL numbers
them, including a later subquery's `max` and the Param a `max` takes when
the plain Aggregate wins its comparison.

#### Fixed

- Fixes RP-2073 (`tests/backlog/test_rp_found_rp1747.py::test_a_select_list_minmax_initplan_is_numbered_after_its_own`,
  `tests/backlog/test_rp_minmax_initplan_numbers.py`).
