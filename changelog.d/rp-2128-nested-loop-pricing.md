### EXPLAIN prices a Nested Loop under a Sort, and beside an expression filter, as PostgreSQL does

`EXPLAIN` of a two-table join with no equality between the tables now draws
and prices the Nested Loop PostgreSQL plans when the query has an ORDER BY
or a side is filtered by an expression comparison. Both cases used to print
every cost as zero and keep the written order. `select f.c, e.t from e join
f on e.a > f.a and f.c % 2 = 0 order by f.a desc` now puts the filtered `f`
outer (one row estimated) under a priced Sort, as PostgreSQL 15.20 does.

#### Fixed

- `secantus-pg`: a two-table Nested Loop under a Sort is priced as the
  join's cheapest unordered path, with the Sort priced over it (RP-1056's
  `cost_sort`), as a hash join under a Sort already was.
- `secantus-pg`: a side of such a loop filtered by an expression comparison
  pushed to its scan (`length(e.b) > 1`, `f.c % 2 = 0`) is priced with that
  comparison in its Filter, as a hash join's side is, where its table has
  no index. That prices a cross join, a `<>` join and a `<` join beside
  such a comparison, under an aggregate too.

Partly fixes RP-2128
(`tests/backlog/test_rp_sort_ties.py::test_a_filtered_side_is_the_nested_loops_outer`).
The rows of such a join still come out of its written order's loop, which
RP-2128 keeps open
(`tests/backlog/test_rp_sort_ties.py::test_a_join_of_no_equality_runs_in_the_plans_order`).

Partly fixes RP-1565
(`tests/backlog/test_rp_explain_costs.py::test_plan`: `a cross join beside
an expression qual is priced`, `a not-equal join beside an expression qual
is priced`, `an inequality join beside an expression qual reads the index`,
`an aggregate over a cross join beside an expression qual is priced`). Its
LEFT JOIN with an `IS NULL` filter stays open.
