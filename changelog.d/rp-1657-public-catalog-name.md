### Rust PG server: `public` can hold a table named as a catalog

`create table public.pg_class (x int)` made a table on PostgreSQL and was
42P07 here, because `public`'s relations and the system catalogs were both
stored under their bare names. A `public` relation named as a `pg_catalog`
relation is now keyed `public.name`, and the two stay apart as PostgreSQL
keeps them: `pg_class` finds the catalog while `pg_catalog` leads the
search path and the table when `public` is named before it, and the
table's `pg_class` row, `regclass`, views over it and DROP name it as
PostgreSQL does.

#### Fixed

- Fixes RP-1657 (tests/backlog/test_rp_found_rp1362.py::test_public_can_hold_a_catalogs_name, tests/backlog/test_rp_found_rp1362.py::test_public_table_of_a_catalogs_name_kept_apart)

The same change fixes RP-1645, the same gap filed earlier: `create table
public.pg_class (zz int)` is `CREATE TABLE`
(`tests/backlog/test_rp_found_rp1361.py::test_table_named_as_a_catalog`).
