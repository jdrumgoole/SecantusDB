### An aggregate over a time-series collection counts its interrupt checks as mongod does

The slow-query line of an `aggregate` over a time-series collection, of a
`$unionWith` of one, and of a `pipeline` `$lookup` whose first correlated stage
is not its first, prints `numInterruptChecks` as `mongod` 8.2.11 does, and
each `getMore` of their cursors too.

#### Added

- `numInterruptChecks` for an `aggregate` over a time-series collection read
  through the buckets in order, with stages that add, drop or pass on
  documents one for one (`$addFields`, `$set`, `$unset`, `$project`,
  `$match`, `$skip`, `$limit`, `$unwind`). `mongod` runs it as a view: it
  takes the global lock for the view and again for the buckets, then for each
  buffer its cursor stage loads, and ticks the pipeline's checker for each
  `getNext` of `$_internalUnpackBucket` (one a measurement) and of the cursor
  stage (one a bucket). The unpacking stage takes in the `$match`es that
  follow it as its event filter, or else the exclusion `$project` that
  follows it, so neither is a stage of its own. The statement now takes the
  global IS twice for such an aggregate, as `mongod` does (`locks` reads `r:
  3` for a first batch from one buffer, where this server read 1).
- `numInterruptChecks` for a `$unionWith` of a time-series collection, whose
  sub-pipeline is planned and locked afresh when the cursor reaches it.
- `numInterruptChecks` for a `pipeline` `$lookup` with a stage no `let`
  variable reaches ahead of the first one that does: the sequential document
  cache keeps what the first local document's run of those stages passed on,
  and each document reads it and runs the rest.
- Narrows RM-1101: a time-series aggregate with a blocking stage, an
  inclusion `$project`, a `$replaceRoot`, a stage naming the meta field, an
  index or a collation, and a `$unionWith` of one with a `$match` behind a
  stage of its pipeline, are still open
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_shape_not_yet_modelled_counts_its_interrupt_checks`;
  the regression tests are
  `test_an_aggregate_of_a_time_series_collection_counts_its_interrupt_checks`,
  `test_a_union_of_a_time_series_collection_counts_its_interrupt_checks` and
  `test_a_pipeline_lookup_behind_a_cached_prefix_counts_its_interrupt_checks`).
