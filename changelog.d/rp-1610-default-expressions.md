### A constant-expression DEFAULT reads back as written

`pg_get_expr` over `pg_attrdef` printed the folded value of a DEFAULT written
as an ARRAY constructor, a subscript of one or a COALESCE (`5`, `'{4,5}'::integer[]`,
`3`); PostgreSQL stores such a default unfolded, and the Rust PostgreSQL server
now prints it as PostgreSQL 15.20 does: `(ARRAY[4, 5])[2]`, `ARRAY[4, 5]`,
`COALESCE(NULL::integer, 3)`, slices and typed NULLs included.

#### Fixed

- Fixes RP-1610 (tests/backlog/test_rp_found_rp1352.py::test_pg_get_expr_of_a_constant_expression_default),
  with tests/backlog/test_rp_found_rp1352.py::test_pg_get_expr_of_more_constant_expression_defaults.
