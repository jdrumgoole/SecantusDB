### `pg_stat_get_replication_slot` answers as PostgreSQL 15 does

The Rust PostgreSQL server refused `pg_stat_get_replication_slot` with
0A000, so a query or view reading it laterally over `pg_replication_slots`
failed.

#### Fixed

- `pg_stat_get_replication_slot(name)` returns its record of ten OUT
  columns: the slot's name, every counter zero and `stats_reset` NULL, as
  PostgreSQL 15 answers a slot with no decoding statistics.

Fixes RP-1712 (tests/backlog/test_rp_found_rp798.py::test_a_lateral_pg_stat_get_replication_slot)
