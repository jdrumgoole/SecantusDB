### Every `$lookup` mongod runs prints the yields it makes, at any iteration setting

With `internalQueryExecYieldIterations` set, an `aggregate` over a `$lookup`
now prints mongod 8.2.11's `numYields` for each way mongod runs the join, in
the command's line and profile entry and in each `getMore`'s, instead of none
(or, for a `$lookup` with a sub-pipeline or one that absorbs an `$unwind`, a
count short of mongod's).

#### Added

- An indexed loop join pings for each local row it is asked for: its `ixseek`
  for each entry of an interval and for the interval's end, its `seek` for each
  record, and the group of the matches once (ported from
  `buildIndexJoinLookupStage`). A nested loop join pings `foreign + 2` for
  each local row (`buildNljLookupStage`), and a dynamic indexed loop join
  either, by the branch each row takes.
- A `$lookup` under a `$group` pings for the local rows, the join and the
  groups, added.
- A `$sort` behind the groups of a `$group` pings as the groups are pulled
  through the cursor stage whatever their number: the `numYields` of a `$sort`
  behind 32 or more groups at more than one iteration are no longer withheld.

#### Fixed

- The query a `$lookup` with a sub-pipeline (or one that absorbs an `$unwind`)
  runs for each local row is run under the plan cache, and its executor's pings
  are its trial period's works, then the results the trial buffered and the
  end of the plan, over a tracker of its own that restarts when the plan is
  chosen (`MultiPlanStage::pickBestPlan`, `CachedPlanStage::pickBestPlan`,
  `getTrialPeriodNumToReturn`, r8.2.11). The count was one work short of the
  results and the end for each executor, and shared the operation's tracker.
  Fixes RM-355 in part
  (`tests/mongod_live/test_yield_iterations.py::test_a_lookup_mongod_runs_in_the_classic_engine_pings_for_each_sub_pipeline_executor`).
