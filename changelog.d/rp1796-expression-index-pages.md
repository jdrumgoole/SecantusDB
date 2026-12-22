### An expression index's B-tree holds its keys

The Rust PostgreSQL server's model of an expression index's B-tree took
every row's key as NULL: rows are placed in the index before the hidden
field that stores the expression's value is written. Over 5,000 rows an
index on `lower(t)` recorded 15 pages where PostgreSQL 15.20 records 24,
and one on `(a * 2)` 15 where it records 16.

#### Fixed

- Each row's key in an expression index is now computed from the index's
  expressions, as `FormIndexDatum` does, and its tuple attributes take the
  expressions' result types, so `relpages`, `pg_relation_size` and the
  costs that read them match PostgreSQL's.

Fixes RP-1796 (tests/backlog/test_rp_found_rp1070_expr.py::test_an_expression_index_has_its_pages)
