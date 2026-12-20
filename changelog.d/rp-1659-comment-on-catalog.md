### Rust PG server: COMMENT ON a system catalog

`COMMENT ON TABLE pg_class` and `COMMENT ON COLUMN pg_class.relname` are
accepted for the catalog's owner, as on PostgreSQL 15.20, instead of
42P01; the comment is kept in `pg_description` under the catalog's
`pg_class` oid and column number.

#### Fixed

- `COMMENT ON TABLE` / `COLUMN` of a system catalog stores the comment,
  read back by `obj_description` / `col_description`; a missing column is
  42703 and a role that does not own the catalog 42501.

Fixes RP-1659 (tests/backlog/test_rp_found_rp1362.py::test_comment_on_a_catalog)
