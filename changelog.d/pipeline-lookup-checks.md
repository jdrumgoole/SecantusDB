### A classic `$lookup` counts mongod's interrupt checks

An `aggregate` with a `$lookup` that has a `pipeline` (with or without `let`),
and the `$unwind` of its `as` that mongod folds into it, now prints mongod
8.2.11's `numInterruptChecks`, the first batch and each `getMore` alike. The
count is ported from `document_source_lookup.cpp`, not fitted: the
sub-pipeline is planned and read through a cursor stage of its own for each
local document, its stages tick the one checker of the `$lookup`'s own
expression context, the first two runs of its query are trials of the plan
cache (`setForcePlanCache`) and one that no `let` variable reaches runs once,
a cache stage serving the rest.

#### Fixed

- Part of RM-1101: a `$lookup` with a `pipeline`, and one with an `$unwind`
  after it, printed no count
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_pipeline_lookup_counts_its_interrupt_checks`).
  Still open: a `$lookup` behind a blocking `$sort`, a sub-pipeline with a
  blocking stage, and the other shapes the item lists.
