### A transaction's `$lookup`, a `$lookup` sub-pipeline's grants and an `_id` aggregate with no first batch count their interrupt checks as mongod does

The `Slow query` line's `numInterruptChecks`, and the lock grants and
admissions behind it, follow mongod 8.2.11's mechanism for these shapes
instead of printing none or a different count.

#### Fixed

- A `$lookup` in a transaction counts the plain read's checks and the
  statement's, with one more grant for the foreign collection's lock (29 for
  a `localField` lookup, 31 for the `pipeline` form over twelve documents);
  the stages a transaction refuses (`$unionWith`, `$collStats`,
  `$indexStats`, `$out`, `$merge`) are refused after the statement's locks
  and count 27.
- A classic `$lookup`'s sub-pipeline is prepared under a global IS grant and
  execution ticket of its own and read under another, two of each for each
  local document where this server took one (63 admissions and a global `r`
  of 62 over thirty documents); the plan cache's two forced trials make the
  planner's checks and the runs after them one check for each scan.
- A `$lookup` whose own pipeline holds a `$sort`, or a `$match` ahead of
  its correlated one, counts its checks.
- `{_id: 1, x: 1}` sorted by `x` over `_id_` and `x_1` counts 5 as on mongod,
  not 8: an equality on a unique single-field index clears the other
  indexes' assignments before the enumerator sees them.
- An `_id` aggregate with `batchSize: 0` makes its express executor's check
  in the `getMore`, not in the first reply.
- Fixes part of RM-355 and RM-1101
  (`tests/backlog/test_rm_355_364.py::test_a_transactions_pipeline_stages_count_their_interrupt_checks`,
  `tests/backlog/test_rm_1101_aggregate_checks.py::test_a_pipeline_lookup_takes_two_global_grants_for_each_local_document`,
  `::test_a_lookup_whose_sub_pipeline_sorts_counts_its_interrupt_checks`,
  `::test_an_id_equality_beside_an_indexed_predicate_enumerates_one_plan`,
  `::test_an_id_aggregate_with_batch_size_zero_makes_its_express_check_in_the_get_more`).
  Files no new item: a refused `$planCacheStats` in a transaction (25
  checks) is RM-355's gap test, a `$group` or `$count` in a sub-pipeline
  RM-1101's.
