### Rust MongoDB server: a nested loop `$lookup` under a collation is explained as SBE

mongod 8.2 joins a `$lookup` by `NestedLoopJoin` when no index serves it and
no hash join is possible, under a collation too, and explains it as SBE. The
Rust MongoDB server declined that join under a collation and explained a
classic `$cursor` and `$lookup`.

#### Fixed

- A `$lookup` under the command's `collation`, or over a local collection
  with a default one, that is joined by a nested loop (`allowDiskUse: false`,
  or a foreign collection past 10,000 documents) is explained as mongod 8.2.11
  explains it: the local keys are a `collArrayToSet` under the plan's
  collator, and each foreign document's keys are matched under it.
  Fixes RM-859
  (tests/backlog/test_rm_lookup_sbe.py::test_a_nested_loop_join_under_a_collation_is_explained_as_sbe).
