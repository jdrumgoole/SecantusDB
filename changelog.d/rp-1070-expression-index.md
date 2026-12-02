### Rust PG server: ANALYZE measures an index's expressions, and EXPLAIN prices their conditions

`explain select b from t where lower(t) = 'x1'` over an analysed table
with an index on `lower(t)` printed the comparison as the scan's `Filter`
at `cost=0.00..0.00`, and ANDed with another clause a Seq Scan. PostgreSQL
15 prints it as the index's `Index Cond` (or a bitmap scan's `Recheck
Cond`) with its costs, estimated from the statistics ANALYZE keeps of the
expression.

#### Fixed

- ANALYZE (without a column list) measures every expression an index
  keys, over the rows its predicate admits, as `compute_index_stats`
  does: a `pg_statistic` row under the index for each expression column,
  shown in `pg_stats` with the index as `tablename`, and dropped with the
  index.
- An index's expression columns have their `pg_attribute` rows, named as
  PostgreSQL names them (`lower`, `expr`, `lower1`, ...) and typed as the
  expression is.
- EXPLAIN prices a comparison of an expression an index keys alone (`=`,
  a range, `BETWEEN`, an `IN` list, written either way round) from those
  statistics, as an Index Scan, a Bitmap Heap Scan or a Seq Scan, prints
  it as the index's condition with the expression on the left, and
  charges evaluating the expression wherever the clause runs on the heap
  (a filter, an `OR`, a bitmap scan's recheck). An index made after the
  table's ANALYZE prices with PostgreSQL's defaults.
- A comparison of an expression no index keys (`upper(t) = 'X1'` beside
  an index on `lower(t)`) is priced, where any expression index on the
  table had left it unpriced.

Fixes RP-1070 (tests/backlog/test_rp_found_rp693.py::test_explain_expression_index_with_a_filter, tests/backlog/test_rp_found_rp693.py::test_explain_prices_an_expression_index, tests/backlog/test_rp_found_rp693.py::test_analyze_keeps_an_expression_index_statistics).
