### A time-series read beside an index names mongod's plan over the buckets

The Rust MongoDB server's slow-query line and profile entry for a
time-series read that filters a measurement field now name the plan
mongod's planner takes over the buckets, the one the read itself uses,
rather than an index scan of the measurement filter.

#### Fixed

- `{v: {$gt: 3}}` beside an index on `v` names `COLLSCAN`, and a bound on
  the time field beside an index on it `CLUSTERED_IXSCAN`, as mongod 8.2.11
  does.

Fixes RM-985 (tests/backlog/test_rm_found_2026_12_01_rm938.py::test_a_time_series_filter_beside_an_index_names_the_buckets_plan)
