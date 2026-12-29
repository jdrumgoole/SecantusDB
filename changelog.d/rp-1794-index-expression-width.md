### Rust PG server: ANALYZE measures a passed-through index expression at the heap datum's width

An index on `coalesce(t, '')` now records `pg_stats.avg_width` 5 for
`'x'||i` values, as PostgreSQL 15 does: COALESCE, NULLIF, GREATEST /
LEAST and CASE hand the column's own datum through with its 1-byte
varlena header, where it was measured as a computed 4-byte-header value.

#### Fixed

- Fixes RP-1794 (tests/backlog/test_rp_found_rp1070_expr.py::test_a_passed_through_index_expression_keeps_its_width)
