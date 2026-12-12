### A `$lookup` over a time-series collection counts its interrupt checks

`numInterruptChecks` on the aggregate and its `getMore`s now follows
mongod 8.2.11 for a `$lookup` over a time-series collection (planned afresh
for each local document, as over a view), a `$limit` that cuts a
`$lookup` sub-pipeline short (mongod's forced plan cache multi-plans even a
single plan, and replans past ten times its works), a `$lookup` over a view
of a collection that is not there, and an uncached nested `$lookup`.

#### Fixed

- RM-1101 (partly): the shapes above. Gap tests:
  `tests/backlog/test_rm_1101_aggregate_checks.py`
  (`test_a_lookup_over_a_time_series_collection_counts_its_interrupt_checks`,
  `test_a_limit_that_cuts_a_lookups_sub_pipeline_short_counts_its_interrupt_checks`,
  `test_a_lookup_over_a_view_of_a_missing_collection_counts_its_interrupt_checks`).
