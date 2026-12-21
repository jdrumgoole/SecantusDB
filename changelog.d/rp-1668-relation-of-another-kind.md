### Rust PG server: a view or an index is found as the relation it is

`LOCK TABLE`, `CREATE TABLE ... (LIKE ...)`, `COMMENT ON COLUMN`,
`ALTER TABLE ... RENAME` and a query naming a view or an index looked only
for a table and answered 42P01. Each now finds the relation by its name, as
PostgreSQL does in `pg_class`, and acts on it or refuses it by its kind.

#### Fixed

- `LOCK TABLE` of a view locks it; of an index it is 42809 `cannot lock
  relation`.
- `CREATE TABLE ... (LIKE v)` of a view copies the view's columns.
- `COMMENT ON COLUMN` of a view's column is kept under the view's oid and
  the column's attnum, and `col_description` reads it back.
- `ALTER TABLE ix RENAME TO ...` of an index renames it; `COMMENT ON
  COLUMN` of an index's column is 42809 `cannot set comment on relation`.
- A query or DML naming an index is 42809 `"ix" is an index`, also for an
  index made earlier in the same transaction.

Fixes RP-1668 (tests/backlog/test_rp_found_rp1363.py::test_relation_of_another_kind, tests/backlog/test_rp_found_rp1363.py::test_relation_of_another_kind_reads_back)
