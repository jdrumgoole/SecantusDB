### ALTER TABLE on a partition answers as PostgreSQL's does

A partition is read through a view over its parent, and the planner took
it for that view: `ALTER TABLE` and `RENAME` on a partition were refused as
`ALTER VIEW`, and the checks that validate existing rows read none.

#### Fixed

- Dropping or retyping a partition's column is 42P16 `cannot drop (alter)
  inherited column`, renaming one is 42P16 `cannot rename inherited column`,
  and adding one is 42809, as in PostgreSQL 15.
- `ALTER TABLE <partition> RENAME TO` renames the partition.
- `SET NOT NULL`, `ADD CHECK` and `ADD FOREIGN KEY` on a partition check the
  partition's rows, which live in its tree's root.

Fixes RP-1963 (tests/backlog/test_rp_found_rp1449.py::test_a_partitions_inherited_column_is_refused_by_name, tests/backlog/test_rp_found_rp1449.py::test_alter_table_on_a_partition_is_a_tables)
