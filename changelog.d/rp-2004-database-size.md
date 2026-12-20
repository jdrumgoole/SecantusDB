### `pg_database_size` answers each database's own size

`pg_database_size` of a database other than the connected one summed the
connected database's tables, so every database read the same size.

#### Fixed

- `pg_database_size(name)` and `pg_database_size(oid)` now sum the named
  database's own tables, read through the catalog that database keeps, as
  PostgreSQL's `calculate_database_size` sums that database's directory.
  Fixes RP-2004 (tests/backlog/test_rp_database_size.py::test_another_database_has_its_own_size)
