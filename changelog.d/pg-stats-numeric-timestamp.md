### `pg_stats` shows numeric, timestamp and timestamptz columns

The Rust PostgreSQL server's `pg_stats` (and `pg_statistic`) now has a row
for an analysed `numeric`, `timestamp` or `timestamptz` column, as
PostgreSQL's does. ANALYZE already gathered these columns' statistics for
the planner, but they could not be shown.

#### Fixed

- A `numeric` column's most common values and histogram show the datum
  ANALYZE kept at its own scale (`2.00`, not `2`): the first sampled of
  its equal values, as PostgreSQL's `compare_scalars` keeps it.
- A `timestamp` or `timestamptz` column's values print in the session's
  `DateStyle` and `TimeZone`, `infinity` included.

Fixes RP-1969 (tests/backlog/test_rp_found_rp1416.py::test_pg_stats_has_a_row_for_timestamp_and_numeric_columns)
