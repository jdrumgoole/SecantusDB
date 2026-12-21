### `ALTER STATISTICS ... SET STATISTICS` records its target

The Rust PostgreSQL server answered `ALTER STATISTICS ... SET STATISTICS n`
but left `pg_statistic_ext.stxstattarget` at -1. It now stores the target,
lowers one above 10000 to 10000 with PostgreSQL's WARNING, and refuses one
below -1 with 22023 before looking the object up, as `AlterStatistics` does.

#### Fixed

- Fixes RP-1721 (tests/backlog/test_rp_found_rp1418.py::test_alter_statistics_records_its_target)
- Regression test: tests/backlog/test_rp_found_rp1418.py::test_alter_statistics_target_bounds
