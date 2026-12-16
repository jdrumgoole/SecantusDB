### Slot-based cursors ping in each `getMore`, a retryable `findAndModify` counts its image write's check, and a time-series `$set` ahead of a `$limit` counts its buffers

`internalQueryExecYieldIterations` now moves a slot-based pipeline's cursor
the way it moves `mongod` 8.2.11's: each `getMore` of a cursor the first batch
left open prints the yields and interrupt checks of the pings it makes, and a
retryable `findAndModify` that writes counts the one check `mongod` makes
keeping its image. A time-series `$set` ahead of a `$limit` beside a `$match`
on measurements reads and prints the classic buffers of 32 buckets.

#### Fixed

- A `getMore` of a cursor over a `$group`, `$sortByCount`, `$bucket` (a
  `$project` behind it, a `$match` or a second `$group` before it) printed
  no `numYields` and, with the first batch's, a wrong `numInterruptChecks`.
  It now pings once for each group its batch holds and once for the end it
  finds, over the tracker the batch before left (ten groups in batches of
  two at three iterations yield 4, 1, 0, 1, 1 and 0 times); a blocking last
  stage, or stages behind the pushed ones that load the cursor stage's first
  buffer, take every group in the command and ping nothing after. Where the
  yields are not modelled the line prints no interrupt checks either.
- A retryable `findAndModify` kept its image with no ping of the interrupt-only
  update plan `writeToImageCollection` runs, one check fewer than `mongod` at
  one iteration (177 and 176 for 30 documents). The plan's one `work()` is one
  ping of a tracker of its own (`deadline::interrupt_only_pings`).
- A time-series `[$sort {m}, $match {v}, $set, $limit, $project]` printed no
  count; it reads 32 of 300 buckets as `mongod` does, and 96, or all of them,
  as the limit asks.
- Fixes part of RM-355 (`tests/mongod_live/test_yield_iterations.py::
  test_a_retryable_find_and_modifys_image_write_pings_its_own_tracker`,
  `test_a_cursor_left_open_over_a_slot_based_pipeline_pings_in_each_get_more`)
  and RM-363 (`tests/backlog/test_rm_355_364.py::
  test_a_time_series_set_ahead_of_a_limit_counts_the_classic_buffers`).
