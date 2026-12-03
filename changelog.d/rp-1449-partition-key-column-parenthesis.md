### Rust PG server: a partition key column may be named like an expression, and stays as long as the key does

The catalog kept a partition key column's name and a key expression's SQL
in one list and told them apart by a leading parenthesis, so a column
named `"(x"` was read as an expression and `CREATE TABLE ... PARTITION BY
LIST ("(x")` failed with a syntax error. Each key now records whether it
is an expression, as `pg_partitioned_table.partattrs` does with its 0.
Tables partitioned before keep working: with no record, a parenthesised
entry is an expression, as no key column could then start with one.

#### Fixed

- `create table k ("(x" int) partition by list ("(x")` creates the table,
  and `pg_get_partkeydef` prints `LIST ("(x")`. Rows route by the column,
  its partitions' constraints and the unrouted-row error name it quoted,
  `partattrs` points at it, and renaming it renames the key. Fixes
  RP-1449
  (`tests/backlog/test_rp_found_rp1229.py::test_a_key_column_may_start_with_a_parenthesis`).
- A column of a partitioned table's key, named in it or read by a key
  expression, can no longer be dropped or retyped: `ALTER TABLE ... DROP
  COLUMN` and `ALTER COLUMN ... TYPE` are 42P16 `cannot drop column "x"
  because it is part of the partition key of relation "k"` (`cannot alter
  column ...`), as on PostgreSQL. Both used to succeed, the drop leaving a
  key over a column that no longer existed. Fixes RP-1962
  (`tests/backlog/test_rp_found_rp1449.py::test_a_partition_key_column_can_be_neither_dropped_nor_retyped`).
