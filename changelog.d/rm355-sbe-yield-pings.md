### A slot-based pipeline's `numYields` counts the pings of its stages

With `internalQueryExecYieldIterations` set, the Rust MongoDB server's
`numYields` for a pipeline mongod runs in its slot-based engine (SBE) fell
short of mongod 8.2.11's: a `$group` of three groups over `n` documents yields
`n + 5` times at one iteration, where the server counted `n + 1`. The pings
are now those of mongod's stages, read from r8.2.11
(`PlanStage::checkForInterruptAndYield` at the top of each `getNext` of a
`ScanStage`, an index scan, a sort's output and a `HashAggStage`; the SBE plan
executor pings none of its own): a scan pings once for each document and once
for its end, an index scan once for each key it returns, each fetch under it
once (a `LimitSkipStage` of one over a seeking `ScanStage`), a sort once for
each document out and once at its end, and a `$group`, `$count`,
`$sortByCount` or `$bucket` once for each group and once at its end. A plan
or pipeline this does not model, such as an index scan of several intervals, a
pushed `$lookup`, or a cursor whose first batch did not take the whole
result, prints no `numYields` on its log line or profile entry rather than a
wrong one.

A yield inside a cursor stage's buffer load now takes a second execution
admission, as mongod's does (the plan returns the buffer's ticket and takes
another), in the command that loads the buffer and in each `getMore`. An
`_id` equality, which mongod's express executor reads with no yield policy,
no longer pings.

#### Fixed

- `numYields` of a pipeline mongod runs in SBE, with
  `internalQueryExecYieldIterations` set (RM-355,
  `tests/mongod_live/test_yield_iterations.py::test_a_slot_based_pipeline_pings_from_its_stages`).
- The second admission of a yield in a pipeline's cursor stage (RM-355,
  `test_a_yield_inside_the_cursor_stage_takes_a_second_admission`).
- An `_id` equality yielded once at one iteration (RM-355,
  `test_an_id_equality_never_yields`).
