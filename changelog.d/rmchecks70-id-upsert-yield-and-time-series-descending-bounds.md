### An `_id` upsert yields as mongod's does, and a time-series read behind a descending meta sort within bounds reads from their end

Three more figures on the slow-query line and in `explain` now match `mongod`
8.2.11.

#### Fixed

- An `_id` equality with `upsert: true` (`update`, `findAndModify`, over a
  document or an insert) pings the executor's yield policy once, where the
  express write for a plain `_id` update has none: at
  `internalQueryExecYieldIterations` of 1 it yields once and counts the
  re-taken locks among its `numInterruptChecks` (22 and one yield over a
  document, 27 and one for an insert, against 17 and 22 and no yield).
  Fixes RM-355 (`tests/mongod_live/test_yield_iterations.py::test_an_id_upsert_pings_the_yield_policy_the_express_path_has_not`).
- A time-series `aggregate` behind a descending `$sort` on the meta field and
  a `$match` that names it (`m > 5`) read the default index from the start of
  its bounds and counted the buckets an ascending sort reads (96 of 300 for
  `[$sort {m: -1}, $match {v >= 100}, $match {v < 300, m > 5}, $addFields,
  $limit 1]`); it reads them from the end, 32 as `mongod` does.
- A time-series `$group` or `$count` behind a `$limit` that stands behind a
  `$set` or `$unset` counts the classic buffers of 32, 64, ... buckets the
  `$limit` ends (32 of 300 for a `$limit` of 7), where it printed no count,
  and 7 where no `$match` stood ahead of the `$set`. Fixes RM-363
  (`tests/backlog/test_rm_355_364.py::test_a_time_series_group_behind_a_limit_after_a_set_counts_the_classic_buffers`,
  `::test_a_time_series_read_behind_a_descending_meta_sort_within_bounds_counts_from_their_end`).
  A `$group` behind a `$skip` and a `$limit` after a `$set` still prints no
  count (16 of 300 on `mongod`).
