### Three more aggregate shapes print mongod's `numInterruptChecks`

Three shapes of the Rust MongoDB server's aggregate lines that printed no
interrupt-check count now print mongod 8.2.11's, each traced to the
mechanism in mongod's source rather than fitted.

#### Fixed

- A time-series `$group` of a `$top`, `$bottom`, `$topN` or `$bottomN` whose
  sort has two parts and the time field second is read a row at a time, as
  mongod reads it (its parallel-arrays check is `or(block, true)`, which the
  vectorizer refuses); every other sort of one to three parts counts as
  blocks. Fixes part of RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_time_series_group_of_a_top_counts_its_interrupt_checks).
- A `$unionWith` of a time-series collection whose `$match` has no
  mixed-schema guard (`$ne`, `$exists`, a time bound) beside a `$project`
  counts the slot-based plan read through the sub-pipeline's own cursor
  stage. Fixes part of RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_union_of_an_unguarded_match_and_a_project_uses_a_cursor_stage).
- A slot-based `$group` then `$project` inside a transaction whose groups fill
  more than one batch counts its first batch and every `getMore`. Fixes part
  of RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_grouped_transaction_that_needs_a_getmore_counts_its_interrupt_checks).
