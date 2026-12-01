### A time-series aggregate's log line names mongod's plan and engine

mongod chooses a time-series pipeline's engine after it has put the bucket
unpacking in front and rewritten what it can onto the buckets. The `Slow
query` line and the profile entry now follow the same steps, as measured on
mongod 8.2.11.

#### Fixed

- `queryFramework` of a time-series `aggregate`: `classic` behind a
  `$limit`, `$skip` or most `$sort`s, for a `$group` mongod rewrites over
  the buckets (a count, each series' last point, a DISTINCT_SCAN) and for a
  `$lookup`; `sbe` for a filter on measurements whose pipeline reads a known
  set of fields. A bucket scan counts its keys for that engine.
- `planSummary` of a time-series read no longer names an index for a `$sort`
  its buckets do not give (`IXSCAN` for `{m: 1, t: 1}`).
  Fixes RM-938 (tests/backlog/test_rm_found_2026_11_30_rm363.py::test_a_time_series_group_names_its_plan_and_engine, tests/mongod_live/test_time_series_engine.py::test_a_time_series_aggregate_names_mongods_plan_and_engine)
