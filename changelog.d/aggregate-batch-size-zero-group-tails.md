### A `batchSize: 0` aggregate over a `$group` with stages behind it counts its interrupt checks as `mongod` does

An `aggregate` with `cursor: {batchSize: 0}` over a slot-based `$group` followed
by classic stages (`$addFields`, `$project`, `$unwind`, `$match`, `$redact`,
`$skip`, `$limit`) now prints the planner's `numInterruptChecks` on its own
line, and its first `getMore` counts one check fewer.

#### Fixed

- The command's line had no `numInterruptChecks` (`mongod` 8.2.11 prints 5),
  and the `getMore` counted one more than `mongod`'s (142 for 141 behind a
  `$limit`, 412 for 411 behind an `$addFields`): the `getMore` of such a
  cursor takes no lock of its own, as one behind a `$sort` does.
  Pinned by `tests/mongod_live/test_yield_iterations.py::test_a_cursor_over_more_than_one_buffer_of_groups_and_a_reading_tail_counts_its_pings`
  at every batch size and with `internalQueryExecYieldIterations` unset, 1 and 3.
  Part of RM-355.
