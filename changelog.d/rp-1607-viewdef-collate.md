### Rust PG server: `pg_get_viewdef` prints a COLLATE as PostgreSQL does

A view over `txt collate "C"` read back as written, unqualified and
unparenthesised; it now prints PostgreSQL's CollateExpr form,
`(t.txt COLLATE "C")`, and `t.txt COLLATE "C"` in pretty mode.

#### Fixed

- `pg_get_viewdef` of a COLLATE, plain and pretty, over an operator, inside a call and under a comparison.

Fixes RP-1607 (tests/backlog/test_rp_found_rp1352.py::test_pg_get_viewdef_of_a_collate)
