### A time-series `$match` on measurements and a `$limit` ahead of a `$group` counts the buckets it read

The slow-query line and profile entry of a time-series aggregate whose
`$match` names measurement fields, followed by a `$limit` and a `$group` or
`$count`, now carry the keys and documents examined, as `mongod` 8.2.11's do.
The cursor stage over `mongod`'s slot-based plan buffers the rows the plan
passes (32, then 64, 128, ...), and the plan reads one bucket at a time until
it has them, handing the rest of a bucket over in the next buffer; this
server reads the buckets the same way.

#### Fixed

- Part of RM-363 (`tests/backlog/test_rm_355_364.py::test_a_time_series_group_after_a_match_on_measurements_and_a_limit_counts_what_it_examined`,
  `::test_a_time_series_group_after_a_match_on_measurements_and_a_limit_beside_other_stages`).
  The shapes that still decline or count wrong are filed in the item with
  their gap test (`::..._beside_more_stages`); the item also records why
  `{v: {$gte: 2}}` is not in the tests (mongod's own count for it is 11 or
  12, by its random insert order of the buckets).
