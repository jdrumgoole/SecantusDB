### Rust MongoDB server: a time bound on a time-series read bounds the buckets it examines

A read of a time-series collection with a bound on its time field now
starts and stops its `CLUSTERED_IXSCAN` at the bucket `_id`s the bound
gives, as mongod 8.2.11 does: 3 of 5 buckets examined for `t < base + 4h`
over a bucket every two hours (the classic engine counts the bucket past
the bound, the slot-based engine does not), in either direction.

#### Fixed

- Fixes RM-1044 (tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_time_bound_on_a_time_series_collection_bounds_what_is_examined, tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_time_bound_bounds_what_the_slot_based_engine_examines)
