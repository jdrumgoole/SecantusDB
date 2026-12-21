### Rust PG server: a relation moves into `pg_catalog`

`ALTER TABLE ... SET SCHEMA pg_catalog` now moves the relation for a
superuser, as PostgreSQL 15 does, where it was refused with 0A000. The
relation is then found by its bare name (the path reaches `pg_catalog`
first) and qualified, and moves and drops like any other.

#### Fixed

- A move into `pg_catalog` or `information_schema` is no longer refused;
  a move into or out of `pg_toast` is refused with PostgreSQL's own
  `cannot move objects into or out of TOAST schema`.

Fixes RP-1853 (tests/backlog/test_rp_found_rp1376.py::test_set_schema_into_pg_catalog)
