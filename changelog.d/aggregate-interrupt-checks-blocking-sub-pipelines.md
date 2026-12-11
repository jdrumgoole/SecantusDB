### A `$lookup` sub-pipeline's blocking stages, and `localField` lookups, count their interrupt checks as mongod does

The Rust MongoDB server printed no `numInterruptChecks` for a `$lookup`
whose own pipeline ends in a `$group`, a `$count` or a `$sort` behind a
classic stage, for a `localField` `$lookup` followed by another `$lookup` or
the `$unwind` it absorbs, and for a refused `$planCacheStats` in a
transaction. Each now counts what mongod 8.2.11 counts, from its mechanism:
a blocking stage pulls its source dry on its first `getNext`, and every
call of every stage ticks the `$lookup`'s own checker.

#### Fixed

- A sub-pipeline's `$group`, `$count` and `$sort` (with the `$project`,
  `$limit`, `$skip` and further blocking stages after it, as the optimizer
  moves them) tick the sub-pipeline's checker as mongod's do.
- Two `localField` `$lookup`s mongod runs in one slot-based plan, one it
  runs ahead of a classic one, and a `localField` `$lookup` with the
  `$unwind` it absorbs, count their checks; each `$lookup` keeps a checker
  of its own, and sub-pipelines of one query shape share the plan cache's
  entry whatever their `as`.
- A transaction's later statement finds a collection an earlier one locked
  held, and takes no grant or check for it; a refused `$planCacheStats`
  takes only the global lock (25 checks).
- Fixes RM-355's refused `$planCacheStats` and second-statement parts
  (`tests/backlog/test_rm_355_364.py::test_a_transactions_refused_plan_cache_stats_counts_its_interrupt_checks`,
  `test_a_transactions_second_statement_finds_a_collection_it_locked_held`)
  and RM-1101's blocking sub-pipeline stages and `localField` lookups
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_lookup_whose_sub_pipeline_blocks_counts_its_interrupt_checks`,
  `test_a_lookup_followed_by_a_lookup_or_an_unwind_counts_its_interrupt_checks`).
  A `$lookup` behind an `$unwind` of another still runs its sub-pipelines
  for a whole unwound document at once (RM-1101).
