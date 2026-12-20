### ALTER TABLE DROP COLUMN no longer drops a column a view reads

The Rust PostgreSQL server dropped a column even when a view read it, leaving
the view failing with 42703 from then on. It now walks `pg_depend` as
PostgreSQL's `reportDependentObjects` does.

#### Fixed

- `ALTER TABLE t DROP COLUMN a` is 2BP01 `cannot drop column a of table t
  because other objects depend on it`, with a DETAIL line `view v depends on
  column a of table t` for each reader, and the view keeps answering.
  `DROP COLUMN ... CASCADE` drops the views and materialized views that read
  the column, with PostgreSQL's `drop cascades to` notice.

Fixes RP-1739 (tests/backlog/test_rp_found_rp1420.py::test_a_column_a_view_reads_is_not_dropped_without_cascade)
