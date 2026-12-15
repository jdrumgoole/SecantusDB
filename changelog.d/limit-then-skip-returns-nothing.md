### An aggregate whose `$skip` takes every document a `$limit` ahead of it passes returns nothing

On the Rust MongoDB server, `[{$limit: 5}, {$skip: 7}]` over 40 documents
returned the 33 documents behind the skip, where mongod 8.2.11 returns none.
The query layer folded the pair into a query with a limit of 0, which it reads
as no limit. A `$skip` that takes everything the `$limit` ahead of it lets
through now returns nothing, with a `$match`, a `$sort`, a transform or
further `$skip` and `$limit` stages around it. A `pipeline` `$lookup` whose
sub-pipeline holds such a pair now prints mongod's `numInterruptChecks`
(14, 41 and 8 over the measured shapes) where it printed none.

#### Fixed

- `aggregate` returns no documents for a `$limit` followed by a `$skip` of at
  least that many. Fixes RM-1101 (tests/backlog/test_rm_1101_aggregate_checks.py::
  test_a_pipeline_lookup_whose_skip_takes_what_a_limit_passes_counts_its_checks,
  tests/mongod_live/test_limit_then_skip_results.py). Its `explain` is still
  not mongod's: RM-10022 (tests/backlog/test_rm_limit_then_skip_plan.py).
