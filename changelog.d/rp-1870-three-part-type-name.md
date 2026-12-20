### Rust PG server: a type named `database.schema.type`

A type name with the current database's name in front now resolves, as
PostgreSQL's `DeconstructQualifiedName` does, and another database's is
refused with 0A000.

#### Fixed

- `1::postgres.pg_catalog.int4` and a column `x postgres.pg_catalog.int4`
  were 42704 `does not exist`; they now name `pg_catalog.int4`. A shell so
  named is `type "postgres.s.sh" is only a shell`, and
  `other.pg_catalog.int4` is 0A000 `cross-database references are not
  implemented: other.pg_catalog.int4`.

Fixes RP-1870 (tests/backlog/test_rp_found_rp1380.py::test_three_part_type_name)
