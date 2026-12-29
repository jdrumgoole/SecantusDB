### Temporary views, as PostgreSQL makes them

The Rust PostgreSQL server makes temporary views. `CREATE TEMP VIEW`
(refused before, 0A000) and a view named in `pg_temp` live in the
session's `pg_temp_N`, and a view whose query reads a temporary table or
view becomes temporary with PostgreSQL's NOTICE `view "v" will be a
temporary view`, where before it was a permanent view that outlived its
table.

#### Fixed

- A view over a temporary relation is temporary (`relpersistence` `t`,
  in the session's temp schema) and is dropped when the session ends, as
  `DefineView` makes it; one the statement named a non-temporary schema
  for is 42P16 `cannot create temporary relation in non-temporary
  schema`, with no position, as PostgreSQL raises it.
- `CREATE TEMP VIEW` and `CREATE VIEW pg_temp.v` make a temporary view.
- A CASCADE notice or a 2BP01 DETAIL names a relation in the session's
  temp schema bare, as PostgreSQL's (that schema is always visible).

Fixes RP-1649 (tests/backlog/test_rp_found_rp1361.py::test_view_over_temp_table_is_temporary,
tests/backlog/test_rp_found_rp1361.py::test_temporary_views_as_postgres_makes_them)
