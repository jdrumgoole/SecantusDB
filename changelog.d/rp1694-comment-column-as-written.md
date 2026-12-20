### `COMMENT ON COLUMN` names the relation as written, and takes a system column

The Rust PostgreSQL server's `COMMENT ON COLUMN` now reports a missing
column with the relation as the statement wrote it
(`column "z" of relation "s.t" does not exist`), as PostgreSQL's
`NameListToString` does, and accepts a comment on a table's system column
(`ctid`, `xmin`, ...), kept in `pg_description` under its negative attnum.

#### Fixed

- Fixes RP-1694 (tests/backlog/test_rp_found_rp1370.py::test_comment_on_column_name_as_written)
- tests/backlog/test_rp_found_rp1370.py::test_system_column_comment_is_read_back
