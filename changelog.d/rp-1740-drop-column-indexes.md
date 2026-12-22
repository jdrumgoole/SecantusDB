### Rust PG server: a dropped column takes its indexes with it

`ALTER TABLE ... DROP COLUMN` now drops every index that reads the
column, as PostgreSQL's `findDependentObjects` does: a UNIQUE
constraint's index (through the constraint), a plain or composite key,
an expression, a partial index's predicate and an INCLUDE column. Before,
the stored index stayed, so `pg_index` kept listing it and a later DROP
TABLE reported it.

#### Fixed

- Fixes RP-1740 (tests/backlog/test_rp_found_rp1420.py::test_a_dropped_columns_index_leaves_pg_index, tests/backlog/test_rp_found_rp1420.py::test_every_index_over_a_dropped_column_goes)
