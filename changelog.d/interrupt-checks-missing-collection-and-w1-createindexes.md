### An aggregate over a missing collection and a `w: 1` `createIndexes` count mongod's interrupt checks

A pipeline over a collection that does not exist has no cursor stage on
`mongod` 8.2.11, so `[{$addFields}]` and a lone `$sample` count 3 checks, not 4.
`createIndexes` under `w: 1` makes no wait for the commit point, so its line
counts 11, 17, 9 or 19 checks (no collection, an empty one, an index already
there, a build) on every run; under the default majority concern the wait adds
5 checks, or 4 on some runs of `mongod` itself (18 or 17, 24 or 23), a count
the scheduler decides, so that test compares everything but it.

#### Fixed

- The missing-collection aggregate counts (RM-1101,
  `tests/backlog/test_rm_1101_aggregate_checks.py::test_an_aggregate_over_a_missing_collection_has_no_cursor_stage`).
- `createIndexes` under `w: 1` no longer counts the majority wait (RM-1104,
  `tests/backlog/test_rm_355_364.py::test_create_indexes_counts_its_own_interrupt_checks`).
