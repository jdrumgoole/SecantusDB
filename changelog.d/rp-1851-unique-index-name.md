### An unnamed UNIQUE constraint's index is named for the bare table

`create table s.u (a int unique)` named the index `s.u_a_key` in
`pg_class`; it is now `u_a_key`, as PostgreSQL names it.

#### Fixed

- The generated `<table>_<cols>_key` name (column-level, table-level and
  `ALTER TABLE ... ADD UNIQUE`, and the name a unique violation reports)
  no longer carries the schema.
  Fixes RP-1851 (tests/backlog/test_rp_found_rp1376.py::test_unique_index_named_without_schema)
