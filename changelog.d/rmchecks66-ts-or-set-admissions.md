### Group reads take mongod's admissions; time-series `$or` and `$set` reads match

A `$group` read through the classic cursor stage, with or without a `$unwind`, now takes one execution admission per buffer load as mongod 8.2.11 does, and a time-series read behind a meta sort is closer to mongod's.

#### Fixed

- `[$group, $unwind]` and a covered `$group` count 3 execution admissions as mongod does (RM-355, `tests/mongod_live/test_yield_iterations.py::test_a_group_read_through_the_cursor_stage_takes_an_admission_for_each_buffer`).
- A `$match` that is an `$or` of the meta field and measurements behind a `$sort` on the meta field counts its rows as mongod does, and a descending sort reads the index from its end (RM-363, `tests/backlog/test_rm_355_364.py::test_a_time_series_sort_on_meta_beside_an_or_of_meta_and_measurements_counts_its_rows`).
- A `$set` or `$unset` ahead of a `$limit` is reported as the classic engine, as mongod runs it (RM-363, `tests/backlog/test_rm_355_364.py::test_a_time_series_set_ahead_of_a_limit_is_read_in_the_classic_engines_buffers`).
