### The Rust PG server plans an index keying columns and expressions

An index such as `(a, lower(t))` now keeps each key in a field of its own, as
a PostgreSQL B-tree keys it, so a WHERE on either the column or the expression
reads it, and EXPLAIN prices the plans PostgreSQL 15 prints. Along the way,
EXPLAIN drops an ORDER BY of an expression the WHERE sets equal to a constant,
prices a Sort whose keys run both ways, and lets an index on an expression give
an ORDER BY its order.

#### Fixed

- An index keying a column and an expression serves both: `a = 5` is an Index
  Only Scan and `lower(t) = 'x50'` a priced Seq Scan, as on 15.20. UNIQUE,
  NULLS NOT DISTINCT, ON CONFLICT, rename, REINDEX CONCURRENTLY and DROP keep
  working over the new layout. An index made before this keeps its old layout
  and is not planned. Fixes RP-1797
  (`tests/backlog/test_rp_found_rp1070_expr.py::test_an_index_keying_a_column_and_an_expression_serves_both`,
  `::test_an_index_keying_a_column_and_an_expression_keeps_every_row`).
- EXPLAIN leaves out an ORDER BY key on an expression the WHERE sets equal to a
  constant, prices a Sort by `lower(t), a DESC`, reads an index on `lower(t)`
  for `ORDER BY lower(t)`, and reads an index on `(lower(t), a desc)` forwards
  or backwards for `ORDER BY a` past `lower(t) = 't3'`
  (`::test_an_ordered_expression_index_serves_its_order`).
- A `NULLS NOT DISTINCT` index build that finds two NULL keys shows them as
  `null` in its DETAIL, as PostgreSQL does.
