### Interrupt checks of a `$lookup` over a view, beside `localField`, or nested

The Rust MongoDB server counted no `numInterruptChecks` for an aggregate
whose `$lookup` reads a view, carries a `pipeline` beside `localField`, or
sits in another `$lookup`'s sub-pipeline, though mongod 8.2.11 does. mongod
runs each of them in its classic engine, a sub-pipeline for each local
document: the views' stages, then the `$match` that `localField` makes, then
the lookup's own stages. This server now builds that sub-pipeline the same
way, and runs a `$lookup` or a plain `$unionWith` among its stages with a
fresh interrupt checker for each document it is given.

#### Fixed

- A `$lookup` over a view (215 and 410 checks over 300 documents and 40), one
  with a `pipeline` beside `localField`, and one with a `$lookup` or a
  `$unionWith` in its sub-pipeline (696 and 1,355) print mongod's
  `numInterruptChecks`. Part of RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_classic_lookup_over_a_view_or_with_nested_stages_counts_its_interrupt_checks).
  A `$lookup` over a time-series collection stays open under RM-1101.
