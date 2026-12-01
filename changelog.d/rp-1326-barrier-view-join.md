### Rust PostgreSQL server: EXPLAIN plans a join to a security barrier view as PostgreSQL does

A `security_barrier` view is never pulled up into the query that reads it,
so PostgreSQL joins its subquery: it reads none of the statistics of the
view's columns, has no index or unique key of its table to use, and
charges `cpu_tuple_cost` a row for the Subquery Scan. It then removes that
node where it only passes the subquery's columns through
(`trivial_subqueryscan`). `EXPLAIN` here printed the join unpriced, with no
join condition, always over the Subquery Scan.

An inner join (a comma join too), a LEFT or a RIGHT join of a table and
such a view on one equality is now planned and priced so. The Subquery Scan
stays only where PostgreSQL keeps it: under a Hash, a Sort, a Materialize
or a hash join of several batches that reads the view's columns in part or
in another order. The join's condition and sort key then name the view's
column, and otherwise its table's. Other shapes keep the plan they had
(RP-1703).

#### Fixed

- `EXPLAIN` of a join to a security barrier view prints PostgreSQL's plan
  and costs. The rows a query returns do not change.
  Fixes RP-1326 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a security barrier view scans its table]).
- The `Join Filter` of an inner Nested Loop of two tables on one equality
  of their columns prints the two in FROM order, as `create_join_clause`
  makes the clause, whichever is the outer side; it was printed as written.
  Fixes RP-1707 (tests/backlog/test_rp_explain_costs.py::test_plan[an inner nested loop's join filter is in from order]).
