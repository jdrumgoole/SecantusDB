### A `$lookup` sub-pipeline's yields are counted for a `$limit`, a `$skip` and results past one load

With `internalQueryExecYieldIterations` set, the query a `$lookup` sub-pipeline
runs for each local row now prints mongod 8.2.11's `numYields` and
`numInterruptChecks` at any iteration setting where it printed none, and where
it printed a count one or two short of mongod's.

#### Fixed

- A sub-pipeline stopped short of its end by a `$limit` of its own: the
  trial's works are the plan's up to the limit's last result, and the limit's
  end is the executor's, over trackers of their own
  (`MultiPlanStage::pickBestPlan`, `CachedPlanStage::pickBestPlan`, r8.2.11).
- A sub-pipeline of more than 101 results: its trial ends at the 101st, and the
  plan's later works are its executor's.
- A sub-pipeline of more than 31 results with no `$limit` pushed into the
  query: its cursor stage loads 32 results, then twice as many, each over a
  tracker of its own (`DocumentSourceCursor::pullDataFromExecutor`). The count
  was a result or two off at any iteration setting but 1 for a foreign side of
  32 documents or more.
- A sub-pipeline with a `$skip`: the discarded works of the `SKIP` stage are the
  plan's like any other.
- A `$lookup` + `$unwind` + `$limit` whose first row's query reads past the
  cursor stage's first load prints no yields, not a count that includes
  loads the cursor never asked for.

Fixes RM-355 in part
(`tests/mongod_live/test_yield_iterations.py::test_a_sub_pipeline_stopped_by_its_limit_pings_through_its_trial`,
`::test_a_sub_pipeline_past_its_trial_or_first_load_pings_a_tracker_for_each`,
`::test_a_sub_pipeline_with_a_skip_counts_the_works_the_skip_discards`,
`::test_a_sub_pipeline_left_part_way_by_a_limit_counts_only_within_its_first_load`).
