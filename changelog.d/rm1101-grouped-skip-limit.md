### A `$group` then `$project` followed by a `$skip` or a `$limit` counts `numInterruptChecks` as mongod does

An aggregate of a slot-based `$group`, a `$project` and a `$skip` or `$limit`
now prints mongod's `numInterruptChecks` on its `aggregate` and on every
`getMore`, inside a transaction or not.

#### Fixed

- mongod's optimizer moves a `$skip` or `$limit` ahead of the `$project`, and
  the stages pull the groups through the cursor stage as they go: a dropped
  group costs the cursor stage's tick, a returned one the cursor stage's, the
  `$skip`'s and the `$project`'s, and the stages ask the cursor stage for
  fewer groups than the batch returns, or more. The cursor stage's buffers
  (lock grants outside a transaction) now load for the pulls the stages make
  of it, over the groups it holds rather than the fewer a `$skip` returns.
  The `aggregate` and the `getMore`s of such a cursor printed no count.
- Fixes part of RM-1101
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_grouped_getmore_with_a_skip_or_a_limit_counts_its_interrupt_checks`).
