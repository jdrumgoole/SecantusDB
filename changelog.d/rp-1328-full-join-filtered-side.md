### Rust PostgreSQL server: EXPLAIN filters a FULL JOIN's subquery on its own table

`EXPLAIN` pulls up a filtered view, a CTE read once or a FROM subquery that
is a FULL JOIN's side, as PostgreSQL does, so its WHERE is the `Filter` of
its own table's scan. It was left as written, and no filter was printed.

#### Fixed

- `EXPLAIN` of a FULL JOIN to a subquery, a view or a once-read CTE with a
  WHERE prints that WHERE on its table's scan, and the join's condition over
  that table's columns. A conjunct over two tables of the side's inner join
  is part of that join's ON, and a FULL JOIN the query's WHERE reduces takes
  the side's WHERE as the join it becomes does. A join below can still be
  removed beside such a table. Each plan is PostgreSQL 15.20's where no cost
  decides it; a FULL JOIN on a column key is still unpriced (RP-1356).
  Fixes RP-1328 (tests/backlog/test_rp_explain_costs.py::test_plan[a full join to a filtered subquery filters its table]).
- Two JOIN sides that are subqueries of one table are named in FROM order
  (`k`, then `k_1`); `EXPLAIN` had swapped the names.
  Fixes RP-1731 (tests/backlog/test_rp_explain_costs.py::test_plan[two subqueries of one table are numbered in from order]).
- A JOIN side that is a subquery named as its own table
  (`(select a as x from k) k`) is pulled up as any other is. So is a join to
  a `security_barrier` view read under that name planned with its table in
  place, its scan named `k k_1` (RP-1703 in part).
  Fixes RP-1732 (tests/backlog/test_rp_explain_costs.py::test_plan[a joined subquery under its table's name]).
- `EXPLAIN` of a `select *` over a join to `(select * from k where ...) k`
  prints that WHERE on the scan of `k`.
  Fixes RP-1733 (tests/backlog/test_rp_explain_costs.py::test_plan[a star over a join to a filtered subquery]).
