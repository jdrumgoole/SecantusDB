### Rust PG server: EXPLAIN plans more joins to a security barrier view over its table

A join to a `security_barrier` view is planned and priced with the view's
table in its place, as PostgreSQL plans the view's subquery, for more shapes
than before: a FULL join, `JOIN ... USING` one column, an ORDER BY above the
join, `EXPLAIN (VERBOSE)` where the view's Subquery Scan is removed and every
column is read, and a qual of the view's own column that PostgreSQL pushes
into its subquery because its operator is leakproof (`subquery_push_qual`):
an ON qual where the join null-extends the view, or an inner join's WHERE.

#### Fixed

- `explain select e.b, kvs.b from e full join kvs on kvs.a = e.a` prints
  `Hash Full Join  (cost=27.50..66.25 rows=1000 width=6)`, `Hash Cond: (k.a
  = e.a)`, over `Seq Scan on k`, as PostgreSQL 15.20 does; it printed an
  unpriced join with no condition over `Seq Scan on k kvs`. The other shapes
  above print PostgreSQL's plans too. An aggregate or LIMIT above the join, a
  third table, a constant on a LEFT join's preserved key, VERBOSE's lists of
  an unread column or a kept Subquery Scan, and a FULL join to a view with a
  WHERE of its own remain (RP-1703); an expression in the select list waits
  on a join with a computed output being priced at all (RP-2041, filed).
  Fixes RP-1703 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a full join to a security barrier view], tests/backlog/test_rp_explain_costs.py::test_plan[a sort over a join to a security barrier view], tests/backlog/test_rp_explain_costs.py::test_plan[a join using to a security barrier view], tests/backlog/test_rp_explain_costs.py::test_plan[an on qual of a security barrier view], tests/backlog/test_rp_explain_costs.py::test_plan[verbose of a join to a security barrier view]).
