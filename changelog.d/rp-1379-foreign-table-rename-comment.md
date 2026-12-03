### Rust PG server: a foreign table can be renamed and commented on

`secantusd-pg` runs `ALTER FOREIGN TABLE ... RENAME TO`, `RENAME COLUMN`
and `COMMENT ON FOREIGN TABLE`, answering and refusing as PostgreSQL 15.20
does.

#### Fixed

- `alter foreign table f rename to g` was 0A000 `this RENAME is not
  supported yet`, and `comment on foreign table f is '...'` was 0A000.
  Both now run; the renames answer `ALTER FOREIGN TABLE` (a column rename
  answered `ALTER TABLE`), and the comment reads back through
  `obj_description`.
- `ALTER FOREIGN TABLE ... RENAME TO`, and `COMMENT ON FOREIGN TABLE`, of a
  relation of another kind (a table, a view, a sequence, an index) is 42809
  `"t" is not a foreign table`; `RENAME COLUMN` takes any relation with
  columns, as PostgreSQL's `renameatt` does.
- `ALTER FOREIGN TABLE s.t ...` of an ordinary table named it `"s.t"` in
  its 42809; it is the bare `"t"`.
- `ALTER TABLE ... RENAME COLUMN` of a missing column carried a position in
  its 42703; PostgreSQL's has none.
- Fixes RP-1379 (`tests/backlog/test_rp_found_rp1220.py::test_foreign_table_rename_and_comment`,
  `test_foreign_table_statements_check_the_kind`).
- Fixes RP-1863 (`tests/backlog/test_rp_found_rp1220.py::test_rename_missing_column_unpositioned`).
