### Rust PG server: a primary key's definition prints its INCLUDE columns

`pg_get_constraintdef` over `PRIMARY KEY (a) INCLUDE (v)` now reads
`PRIMARY KEY (a) INCLUDE (v)`, as PostgreSQL 15 prints it, whether CREATE
TABLE or ALTER TABLE made the key and whether it is DEFERRABLE.

#### Fixed

- CREATE TABLE records a table-level primary key's INCLUDE columns, so its
  index's `indnatts` counts them, and the constraint's text prints them.
  Fixes RP-1585 (tests/backlog/test_rp_found_rp1341.py::test_a_primary_keys_definition_prints_its_include,
  tests/backlog/test_rp_found_rp1341.py::test_a_create_table_primary_keys_include_reaches_the_catalog)
