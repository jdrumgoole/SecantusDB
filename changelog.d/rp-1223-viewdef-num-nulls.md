### `pg_get_viewdef` prints a view calling `num_nulls` or `num_nonnulls`

A view whose definition calls `num_nulls` or `num_nonnulls` now prints the
way PostgreSQL 15 prints it (`SELECT num_nulls(p.k) AS x\n   FROM p;`).
The Rust PostgreSQL server's printer knew no result type for these two
`VARIADIC "any"` built-ins, so it gave up on the whole view and
`pg_get_viewdef` returned the text the view was created with.

#### Fixed

- `num_nulls` and `num_nonnulls` print as PostgreSQL prints a call
  through a `VARIADIC "any"` parameter. Their result is `integer`, and an
  untyped literal argument prints bare (`num_nonnulls(p.k, 'x')`).
- An untyped `NULL` passed to an `"any"` parameter (`num_nulls`, the
  `json` / `jsonb` builders) printed bare (`jsonb_build_object('a', NULL)`).
  PostgreSQL's `get_const_expr` labels a NULL constant with its type, so it
  now prints as `jsonb_build_object('a', NULL::unknown)`.
- Fixes RP-1223 (`tests/backlog/test_rp_found_rp1095.py::test_pg_get_viewdef_of_a_num_nulls_call`,
  `test_pg_get_viewdef_of_a_num_nonnulls_call`).
- Fixes RP-1345 (`tests/backlog/test_rp_found_rp1095.py::test_pg_get_viewdef_labels_an_untyped_null_at_an_any_parameter`).
