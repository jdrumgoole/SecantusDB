### Rust PostgreSQL server: a table that needs one has a TOAST table

A table, partition or materialized view with a column that can be stored
out of line (`text`, `bytea`, an array, a long `varchar`, an unbounded
`numeric`) now has the TOAST table and index PostgreSQL 15's
`create_toast_table` makes, in every catalog a client reads.

#### Fixed

- `pg_class.reltoastrelid` was 0 and no `pg_toast.pg_toast_<oid>` relation
  or `pg_toast_<oid>_index` existed, so `pg_class` held two rows fewer per
  such table. Both relations now draw their oids from the counter after
  the table's row type and before its constraints' indexes, as PostgreSQL
  draws them. They have their `pg_class`, `pg_index` (`oid_ops`,
  `int4_ops`), `pg_attribute` (`chunk_id`, `chunk_seq`, `chunk_data`, all
  stored plain) and `pg_depend` rows. An ALTER that first adds such a
  column makes them, and they stay after the column is dropped. A
  temporary table's are in the session's `pg_toast_temp_N`, which
  `pg_namespace` now lists beside `pg_temp_N`. A DROP's DEBUG2 report
  names both, in PostgreSQL's order.
- RENAME TABLE gave the table's primary key, unique indexes and TOAST
  table new oids, dropped a unique constraint from `pg_class` and
  `pg_constraint`, and renamed a primary key named for the table
  (`t_pkey` became `u_pkey`). As in PostgreSQL, the rename now leaves all
  of them as they were.
- Fixes RP-1140 (`tests/backlog/test_rp_found_rp290.py::test_a_table_with_a_text_column_has_a_toast_table`,
  `test_a_toast_tables_catalog_rows`, `test_which_relations_have_a_toast_table`).
  Fixes RP-1846 (`tests/backlog/test_rp_found_rp1140.py::test_a_renamed_table_keeps_its_indexes_and_constraints`).
  Files RP-1845: a TOAST table cannot yet be named through `regclass`,
  `to_regclass` or a FROM clause. A table created before this change keeps
  `reltoastrelid` 0.
