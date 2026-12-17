### A `$group` of more than 32 groups and a reading tail counts its yields; a time-series sort behind a meta sort plans the index

A cursor over a `$group` of more than one buffer of 32 groups with a
`$unwind`, `$match`, `$redact`, `$skip` or `$limit` behind it prints
`numYields` as `mongod` does, and a time-series `$sort` on a measurement
behind a meta `$sort` and a `$match` names the index plan.

#### Fixed

- A `$unwind`, `$match`, `$redact`, `$skip` or `$limit` behind a
  slot-based `$group` of more than 32 groups printed no `numYields`, in a
  cursor left open and in one the first batch drained. Each buffer of the
  cursor stage pings as the stages pull it, over one tracker that goes on
  between loads and `getMore`s, and a buffer a `$limit` never asks for pings
  nothing (133, 0, 0, 64, ... yields for 100 groups in batches of ten at one
  iteration).
- `[$sort {m}, $match {v}, $sort {v}, ...]` over a time series logged
  `COLLSCAN` where `mongod` 8.2.11 logs `IXSCAN { meta: 1, control.min.t: 1,
  control.max.t: 1 }`: the leading sort on the meta field is pushed below
  the unpacking whatever sort follows it.
- Fixes RM-10044 (`tests/backlog/test_rm_355_364.py::test_a_time_series_sort_on_a_measurement_behind_a_meta_sort_and_match_names_the_index_plan`)
  and part of RM-355
  (`tests/mongod_live/test_yield_iterations.py::test_a_cursor_over_more_than_one_buffer_of_groups_and_a_reading_tail_counts_its_pings`).
