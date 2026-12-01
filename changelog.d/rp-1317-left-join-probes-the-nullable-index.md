### Rust PG server: a LEFT join of a few rows probes its nullable side's index

`EXPLAIN` of a LEFT join whose WHERE cuts its preserved side to a few rows
-- `e left join k on e.a = k.a where e.a < 3`, `k.a` the primary key --
printed a `Hash Left Join` with every cost zero. PostgreSQL 15.20 draws a
`Nested Loop Left Join` into an index scan parameterized by the outer row,
and so does this server now, with its costs, for a RIGHT join written the
other way round too. A LEFT join's nested loop is weighed with its
preserved side outer only, as `match_unsorted_outer` builds it.

#### Fixed

- Fixes RP-1317 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's preserved side cut to a few rows probes the nullable index]), with the regression scenarios beside it.
- A LEFT join's plain nested loop over a tiny nullable side, materialized or not, is priced and drawn instead of an unpriced hash join, and VERBOSE prints its `Output` lists. Fixes RP-1613 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's plain nested loop over a tiny keyed side]).
- `EXPLAIN VERBOSE` prints the `Output` lists of a nested loop into a parameterized index scan where its outer side reads an index range, and of a RIGHT join's. Fixes RP-1614 (tests/backlog/test_rp_explain_costs.py::test_plan[verbose of a nested loop whose outer reads an index range]).
- Files RP-1615 (such a probe beside another clause, a Sort, a Limit or a Memoize), RP-1616 (a bitmap probe of a non-unique index) and RP-1617 (the row order of two right joins).
