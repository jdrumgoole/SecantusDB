### Interrupt-check counts for a contested `$expr`, a `$lookup` that absorbs a `$match`, and a `$unionWith` of `$documents`

The Rust MongoDB server printed no `numInterruptChecks`, or another number
than mongod 8.2.11, for three more shapes. It now counts them as mongod
does, each ported from the r8.2.11 source and checked against mongod.

#### Fixed

- A `find` or `aggregate` with a contested `$expr` equality or range
  (`{$expr: {$eq: ["$x", 3]}, _id: {$gte: 0}}` over an index on `x`) counts
  the planner's checks on its first two runs: the plan enumerator now takes
  the twin predicate (`$_internalExprEq` and its range siblings) the `$expr`
  makes, as mongod's does. A contested join through `let` and `$expr` in a
  `$lookup` sub-pipeline counts 322 and 609, as mongod's. Fixes part of
  RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_find_through_an_expr_twin_counts_its_planning_checks).
- A `$match` on the field a `$lookup` unwinds, behind the `$unwind` the
  `$lookup` absorbed, is taken into the `$lookup` as mongod's optimizer does
  (`_additionalFilter`): no stage of its own, a `$match` at the end of the
  sub-pipeline, and the stage runs in the classic engine. A `$lookup`,
  `$unwind` and `$match` over 300 and 40 documents counts 274 and 348 where
  it counted 279 and 351. The plan cache entry of a `$lookup`'s sub-pipeline
  is keyed by its query's shape, constants out, so two lookups whose queries
  differ in a constant share one entry, as mongod's do (two lookups with
  `y: 1` and `y: 2` counted two checks too many). Fixes part of RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_match_on_an_unwound_lookup_field_counts_as_the_lookups_own).
- A `$unionWith` with no collection, whose pipeline starts with `$documents`,
  counts the checks of the four stages mongod desugars `$documents` into
  (9 and 7 over 300 documents, where it printed none), with the stages after
  it, one `$match` or `$skip` moved ahead of the `$replaceRoot`. Fixes part
  of RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_union_of_documents_counts_its_interrupt_checks).
