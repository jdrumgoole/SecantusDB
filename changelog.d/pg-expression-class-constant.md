### EXPLAIN prices a join whose expression equivalence class a WHERE constant fixes

A join whose ON puts an expression in one equivalence class with two
columns, such as `e.a = k.a - 1 and e.a = k.a`, now prints PostgreSQL's
plan and costs when the WHERE fixes one of those columns to a constant.
The constant joins the class, so no join clause is left: the plan is a
Nested Loop of the two tables, each scan filtered by its column's
equality to the constant and each expression member's (`(a - 1) = 3`).
The same class beside a WHERE over other columns is priced whatever its
conjuncts cost, and each scan's Filter lists the class's restriction
where `order_qual_clauses` sorts it by cost: after a comparison, before
an IN list of five.

#### Fixed

- Rust PG server, EXPLAIN: a two-table inner join on one equivalence
  class of expressions and a column of each table, one column fixed by a
  WHERE constant, is the Nested Loop PostgreSQL 15.20 plans, under a
  Sort, a Limit or an Aggregate, and under VERBOSE. It printed an
  unpriced Hash Join on every ON clause. Fixes RP-1347 in part
  (tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where fixing its column takes the constant],
  tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of an expression class constant],
  tests/backlog/test_rp_explain_costs.py::test_plan[an expression class constant over text]).
- Rust PG server, EXPLAIN: such a class beside a WHERE with an IN list,
  an OR, a pattern match, a null test or a range over a class column is
  priced, and its restriction is ordered among the scan's own quals by
  cost. It was unpriced. Fixes RP-1347 in part
  (tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where in list orders the list last],
  tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where or keeps the or first],
  tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where range over its column]).
