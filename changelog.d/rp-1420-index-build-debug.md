### Rust PG server: index builds, implicit indexes and sequences, and `to_regclass`, report at DEBUG1

At `client_min_messages = debug1` the server now sends what PostgreSQL 15
sends as it makes indexes and sequences: a serial or identity column's
`CREATE TABLE will create implicit sequence`, a constraint's `CREATE TABLE /
PRIMARY KEY will create implicit index` (or `ALTER TABLE / ADD UNIQUE`, or
`EXCLUDE`), and `building index "x" on table "t" serially` for each index
CREATE TABLE, CREATE INDEX, ALTER TABLE, TRUNCATE and REINDEX build, the
TOAST table's index included, with a B-tree's `can safely use
deduplication` / `cannot use deduplication`. `to_regclass` reports the
relation it did not find, as `RangeVarGetRelidExtended` does.

#### Fixed

- An index CREATE INDEX names for itself takes its INCLUDE columns too, as
  `ChooseIndexColumnNames` does: `create index on t (b) include (a)` is
  `t_b_a_idx`, not `t_b_idx`.
- Fixes RP-1420 in part (tests/backlog/test_rp_found_rp1230.py::test_index_builds_and_implicit_objects_report_at_debug1)
