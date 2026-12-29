### A pattern over an indexed expression is estimated from its statistics

With an index on `lower(t)`, `select b from x where lower(t) like 'x1%'`
printed an unpriced Seq Scan. PostgreSQL estimates the pattern from the
statistics ANALYZE keeps of the index's expression. The Rust PostgreSQL
server now reads a LIKE, ILIKE or regex match of an indexed expression as a
match of the expression's own column, so `patternsel` reads those
statistics: `cost=0.00..41.00 rows=1111` over 2,000 rows, as PostgreSQL
15.20 prints.

#### Fixed

- A pattern match of an indexed expression is priced from the
  expression's statistics. Fixes RP-1793
  (`tests/backlog/test_rp_found_rp1070_expr.py::test_a_pattern_over_an_indexed_expression_reads_its_statistics`).
