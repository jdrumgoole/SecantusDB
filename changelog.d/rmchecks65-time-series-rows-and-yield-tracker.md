### Time-series reads behind a sort on the meta field, and the yield tracker, count as mongod's do

A `$sort` on the meta field, a `$match` on measurements, a `$limit` and a
`$project` read the buckets as mongod 8.2.11 does, and the plan executor's
yield tracker is restarted where mongod restarts it.

#### Fixed

- `[$sort {m}, $match {v}, $limit n, $project {v: 1}]` over a time-series
  collection prints mongod's `keysExamined` / `docsExamined` (the
  slot-based engine's buffers of 32, 64, ... rows: 16 of 300 buckets for a
  `$limit` of 7), an exclusion `$project` the classic buffers of 32 buckets,
  and neither prints `hasSortStage` (the sort is the default index's, pushed
  below the unpacking) or a `COLLSCAN` plan summary.
- The plan executor's yield tracker starts again at the end of each
  cursor-stage buffer load (`[{$addFields}]` over 100 documents at
  `internalQueryExecYieldIterations` 10 yields 9 times, as mongod does); a
  whole read behind a blocking stage prints no `numYields` past one buffer
  rather than a continuous tracker's count.
- A `findAndModify` yield takes one execution admission, as an `update`'s
  does, not two.
- Fixes part of RM-363
  (`tests/backlog/test_rm_355_364.py::test_a_time_series_sort_on_meta_beside_a_limit_and_a_project_reads_its_rows_in_buffers`)
  and RM-355
  (`tests/mongod_live/test_yield_iterations.py::test_the_yield_tracker_starts_again_at_each_cursor_stage_load`,
  `::test_a_find_and_modify_yield_takes_one_admission_as_an_updates_does`).
  Both stay open for what is listed under them.
