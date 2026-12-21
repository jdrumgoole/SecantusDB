### Rust PG server: a TOAST table is named and readable

A table's TOAST table now resolves by its name, `pg_toast.pg_toast_<oid>`,
as PostgreSQL 15.20's does.

#### Fixed

- `reltoastrelid::regclass` prints `pg_toast.pg_toast_<oid>` rather than the
  bare oid, `to_regclass` finds the TOAST table and its index, and a
  superuser's `select count(*) from pg_toast.pg_toast_<oid>` reads the
  (empty) table instead of failing 42P01. A `pg_toast_<n>` no table has, or
  a bare TOAST name while `pg_toast` is off the search path, is 42P01 by the
  name as written.
- `CREATE RULE` on a TOAST table found by that name is still 42809
  `relation "pg_toast_<oid>" cannot have rules` with PostgreSQL's DETAIL,
  as it was when only the catalogs' TOAST tables could be named
  (tests/backlog/test_rp_found_rp1362.py::test_rule_on_postgresqls_own_relation).

Fixes RP-1845 (tests/backlog/test_rp_found_rp1140.py::test_a_toast_table_is_named_by_regclass_and_readable)
