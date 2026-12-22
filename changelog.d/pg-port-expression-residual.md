### Rust PG server: the planner port plans a WHERE with expression clauses

EXPLAIN of a single-table SELECT whose WHERE runs comparisons of
expressions with constants per row -- `length(b) > 2`, `abs(a) > 5`,
`a + 1 < 10 and a + 1 > 5`, `lower(b) like 'v1%'` -- is now planned by the
PostgreSQL planner port (`secantus-pgplan`'s `optimizer`), as it already
was for a WHERE of plain column comparisons.

#### Changed

- Each expression conjunct is a clause with no statistics of its own, as
  `clause_selectivity` reads it (`eqsel`'s, `scalarineqsel`'s or
  `patternsel`'s default, two bounds on one expression paired as a
  range), its operators charged per row; the estimate both planners use
  now lives in `optimizer::clausesel`. The plans printed are unchanged
  (tests/test_rust_pgserver_slice.py::test_the_planner_port_plans_a_residual_of_expression_clauses).
