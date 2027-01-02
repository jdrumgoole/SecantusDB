### Window functions, `$densify` and `$fill` now match mongod down to how ties are ordered

A running total over documents that tie on the window's `sortBy` depends on
the order those documents come in, and that is decided by mongod's optimizer:
`[{$setWindowFields: {sortBy: {x: 1}, ...}}, {$sort: {x: 1, v: 1}}]` sorts
once, by `{x: 1, v: 1}`, and adds up the window in that order. The Rust MongoDB
server sorted the window by `x` alone and returned different totals. It now
runs the sort mongod runs: one that took in a `$sort` or another window behind
it, one a `$densify` ahead has made needless, and one an index already
provides, in a pipeline of its own, in a `$facet`, `$lookup` or `$unionWith`,
and through a view.

`$densify` and `$fill` now run as the stages mongod parses them into, so their
sorts are planned, pushed down and explained like any other, and what they
refuse, the limits they run under and the types of the values they make follow
mongod 8.2.11. An `explain` with `executionStats` now answers with the
pipeline's own run-time error where mongod does, and the locks a pipeline's
reads take are counted per batch as mongod counts them.

#### Changed

- A multi-document transaction refuses a `$unionWith`, `$indexStats`,
  `$collStats` or `$planCacheStats` inside the pipeline of a `$facet`,
  `$lookup` or `$unionWith`, and in the view that an `aggregate`, `find`,
  `distinct`, `$lookup` or `$graphLookup` reads, with mongod's 263. It ran
  them before.

#### Fixed

- `$setWindowFields`: the order of documents that tie, with a `$sort`, a
  second window, a `$densify` or an index; the checks of its arguments and the
  order they are made in; partitions, `sortBy` and output paths
  (`tests/mongod_live/test_window_ties.py`, `test_window_arguments.py`).
- `$densify` and `$fill`: values and their types, errors, limits and `explain`
  (`tests/mongod_live/test_densify_and_fill.py`).
- `explain` of a pipeline that fails as it runs
  (`tests/mongod_live/test_explained_runtime_errors.py`).
- `locks.Global.acquireCount.r` of pipelines read through a cursor stage, and
  the admissions and interrupt checks that go with it
  (`tests/mongod_live/test_stage_locks.py`).
- `locks.Global.acquireCount` of an `aggregate` that ends in `$out` or
  `$merge`: for a source that is not there, for one with nothing to write, past
  50 documents, and for a `$merge` that changes nothing
  (`tests/mongod_live/test_write_stage_locks.py`).
- `serverStatus` `operatorCounters` and `aggStageCounters` of pipelines held by
  a `$lookup` or a `$unionWith`, run or explained
  (`tests/mongod_live/test_operator_counters.py`).
- Nested stages in a transaction
  (`tests/mongod_live/test_nested_stages_in_a_transaction.py`).
