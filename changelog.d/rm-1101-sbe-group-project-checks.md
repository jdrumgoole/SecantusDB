### An SBE `$group` followed by a `$project` counts its interrupt checks

The Rust MongoDB server's slow-query line for an aggregate whose `$group`
mongod's slot-based engine runs, followed by stages that pass on one
document for each (`$project`, `$addFields`, `$set`, `$unset`,
`$replaceRoot`, `$replaceWith`), now prints mongod 8.2's
`numInterruptChecks` when its first batch returns every group.

#### Fixed

- The cursor stage's global lock per buffer it loads and each stage's
  `getNext` are counted, as on mongod. Trims RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_an_sbe_group_then_project_counts_its_interrupt_checks);
  `$sample`, `$lookup`, `$unionWith` and `$facet` remain open.
