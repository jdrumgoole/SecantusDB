### Rust PG server: one relation's equalities form PostgreSQL's equivalence classes

PostgreSQL puts the equalities of a WHERE into equivalence classes and
filters by the clauses those classes leave: `b = s and b = 5` is
`(b = 5) AND (s = 5)`, a constant written twice in two types is one
clause, two different constants for one class make the plan a `Result`
with `One-Time Filter: false`, and `a || 'x' = b and b = 'v1'` filters by
`(a)::text || 'x' = 'v1'`. The Rust PostgreSQL server modelled this only
for a column against an integer or text literal; it now builds the
classes as `equivclass.c` does for any expression of the row.

#### Fixed

- A single-relation WHERE's equalities are reduced through their
  equivalence classes, as EXPLAIN prints and prices them on PostgreSQL
  15.20. Fixes RP-1934
  (`tests/backlog/test_rp_explain_costs.py::test_plan[an expression equal to a column fixed by a constant is merged into its class]`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[two expression equalities sharing a column are one class]`).
