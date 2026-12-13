### A grouped `getMore` outside a transaction and a union match that mixes guarded and unguarded predicates count `numInterruptChecks` as mongod does

A `$group` then `$project` whose first batch fills now prints mongod's
`numInterruptChecks` on its `aggregate` and on every `getMore`, outside a
transaction, and a time-series `$unionWith` whose `$match` holds both a
mixed-schema-guarded comparison and an unguarded predicate is classified as
mongod classifies it.

#### Fixed

- The cursor stage's buffers of a `$group` and `$project` read outside a
  transaction are lock grants taken as the stages pull (32 documents, then
  twice as many, `DocumentSourceCursor::loadBatch`); the first batch loads
  only as many as it pulls and never meets the end, and each `getMore` loads
  on. A buffer filled exactly (224 groups) meets no end, so the pull that finds
  it loads once more. The `aggregate` of such a cursor and its `getMore`s
  printed no count.
- A `$match` in a `$unionWith` of a time-series collection was read path by
  path: `{x: {$lt: 9, $ne: 3}}` came out unguarded and ran the slot-based plan
  (11 checks over 700 measurements where mongod counts 8). The guard is the
  buckets' predicate's (`createPredicatesOnBucketLevelField`): an `$and`
  keeps it when any branch does, an `$or` has a predicate only when every
  branch does.
- Fixes part of RM-1101
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_grouped_getmore_outside_a_transaction_counts_its_interrupt_checks`,
  `test_a_union_match_that_mixes_guarded_and_unguarded_predicates_counts_its_checks`).
  Still open there: a union `$match` behind a `$project` that keeps some of its
  fields, and a guarded one beside `$exists`
  (`test_a_union_match_the_optimizer_splits_around_a_project_counts_its_checks`).
