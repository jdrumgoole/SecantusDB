### A `$lookup` sub-pipeline's yields are counted for a cursor left open and for a `$limit` that cuts it part-way

With `internalQueryExecYieldIterations` set, a `$lookup` whose sub-pipeline an
`$unwind` takes in now prints mongod 8.2.11's `numYields` and
`numInterruptChecks` on every line of a cursor left open between batches, and
for a `$limit` that stops the cursor part-way through a row's query after the
cursor stage's first load, where it printed none.

#### Fixed

- The interrupt checks "one or two over" of the declined `$lookup` +
  `$unwind` + `$limit` shape: the rest of a query the cursor never asked for
  was read to learn the plan's works, and that read took the cursor stage's
  global lock for each load and ticked the sub-pipeline's checker for each
  result (`DocumentSourceCursor::loadBatch` loads only when its buffer is
  spent). It is now uncounted; the pings of the loads asked for are kept.
- A cursor left open between batches over such a query: the executor's trial is
  read ahead when the executor is made (`MultiPlanStage::pickBestPlan` buffers
  up to 101 results), each load of the cursor stage is pinged when the stage
  has been handed it, and the plan's end when the stage asks past the last
  result. A load that came back exactly full (a row of 32 results) has not
  found the end, so the stage loads once more, which takes the global lock
  again.

Fixes RM-355 in part
(`tests/mongod_live/test_yield_iterations.py::test_a_sub_pipeline_left_part_way_by_a_limit_counts_only_the_loads_it_asked_for`,
`::test_a_cursor_left_open_over_a_sub_pipeline_pings_as_each_part_is_asked_for`,
`::test_a_cursor_left_open_by_a_limit_in_a_sub_pipeline_counts_the_loads_it_asked_for`).
