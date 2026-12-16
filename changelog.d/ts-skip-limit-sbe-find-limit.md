### Time-series skip and limit, and an SBE find's limit, read as mongod reads them

A time-series `$group` behind a `$skip` and a `$limit` after a `$set` counts the slot-based rows mongod does (16 of 300), a meta `$sort` followed by `$match`, `$limit`, `$set` and `$group` prints mongod's engine, and a `find` under a query setting's `queryFramework: "sbe"` pings and closes as the slot-based cursor does.

#### Fixed

- `queryFramework` for `[$sort {m}, $match, $limit, $set, $group]` over a time series is `sbe`, as on mongod 8.2.11. Fixes RM-10043 (`tests/backlog/test_rm_355_364.py::test_a_time_series_group_behind_a_set_after_a_sort_match_and_limit_names_mongods_engine`).
- A time-series `$group` behind a `$skip` and a `$limit` after a `$set` counts the slot-based engine's rows. Fixes RM-363 (`tests/backlog/test_rm_355_364.py::test_a_time_series_group_behind_a_skip_and_a_limit_after_a_set_counts_the_slot_based_rows`).
- An SBE `find` with a `limit` carries its yield tracker between batches and leaves the cursor open when a batch fills the limit exactly (`tests/mongod_live/test_yield_find_sbe_limit.py`); plain stages behind more than 32 groups at an open cursor count their buffers' yields (RM-355).
