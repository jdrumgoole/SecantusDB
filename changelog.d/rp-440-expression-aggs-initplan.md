### Rust PG server: aggregates of expressions, and expression GROUP BY keys, above an InitPlan's scan are priced

`EXPLAIN` of an aggregate whose argument is an operator expression
(`sum(a + 1)`), or of a GROUP BY of an expression (`upper(b)`, `a % 3`),
over one table whose WHERE compares a column with a FROM-less scalar
subquery now gives PostgreSQL 15's estimates, and an expression GROUP BY
key prints as the expression everywhere.

#### Fixed

- `select b, sum(a + 1) from e where a > (select 5) group by b` was a
  HashAggregate over a Subquery Scan at `cost=0.00..0.00 rows=0 width=0`;
  it is the HashAggregate straight over the Seq Scan, the argument priced
  for every input row as `get_agg_clause_costs` prices it, two identical
  calls sharing one state. The plain aggregate (`select sum(a + 1) from e
  where a > (select 5)`) is priced the same way.
- `select upper(b), count(*) from e where a > (select 5) group by
  upper(b)` is priced as PostgreSQL plans it: the scan computes the key
  for every row it returns and returns the key, not `b`, the output
  target prices the key again for each group, and the groups are counted
  over the columns the key reads. The key prints `upper(e.b)`.
- An expression GROUP BY key printed as its output name: `Group Key:
  upper` where PostgreSQL prints `Group Key: upper(b)`, and `(a % 3)` for
  `a % 3`.

Trims RP-440 (tests/backlog/test_rp_explain_costs.py::test_plan[a grouped sum of an expression above an initplan's scan is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a group by of an expression above an initplan's scan is priced])
Trims RP-1162 (tests/backlog/test_rp_explain_costs.py::test_plan[a hash aggregate over a computed key prints the expression], tests/backlog/test_rp_explain_costs.py::test_expression_group_key_is_printed)
