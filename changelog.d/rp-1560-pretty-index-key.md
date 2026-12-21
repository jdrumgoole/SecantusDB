### A unique violation prints an expression key in its pretty form

The Rust PostgreSQL server's 23505 DETAIL now prints an index's expression
keys as PostgreSQL's `BuildIndexValueDescription` does, through the pretty
`pg_get_indexdef_columns`: `Key ((a::bpchar))=(k) already exists.`, not
`Key (((a)::bpchar))=(k)`.

#### Fixed

- Fixes RP-1560 (tests/backlog/test_rp_found_rp1340.py::test_an_expression_key_is_printed_pretty)
