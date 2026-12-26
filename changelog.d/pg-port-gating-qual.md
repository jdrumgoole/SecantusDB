### EXPLAIN gates a scan with a WHERE that reads none of its columns

A WHERE conjunct that reads no column of the relation it filters, such as
`now() is not null`, `current_user = 'postgres'` or `1 = (select 1)`, is
evaluated once by PostgreSQL rather than for every row: its planner puts
it on a `Result` over the scan as a `One-Time Filter`, and a subquery in
it becomes an InitPlan of that Result. The PostgreSQL server's `EXPLAIN`
printed such a conjunct as the scan's `Filter`, over a table with the plan
unpriced or the subquery written out in it, and with no FROM clause it
left `select 1 where now() is not null`'s filter out of the plan. It now
draws and prices these plans as PostgreSQL does: the scan's startup counts
the conjunct once, an index scan's does not, and the InitPlans are charged
where PostgreSQL charges them. A FROM-less WHERE over two InitPlans is now
priced with its operators too.

#### Fixed

- Fixes RP-2138 (`tests/backlog/test_rp_found_rp303.py::test_a_qual_reading_no_column_gates_the_scan`,
  `tests/backlog/test_rp_gating_qual.py`).
