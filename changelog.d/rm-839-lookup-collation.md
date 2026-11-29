### A `$lookup` under a collation is explained as SBE

The Rust MongoDB server now explains a `$lookup` under the command's
`collation`, or over a local collection with a default one, as mongod 8.2
runs it in its slot-based engine: the collator is a constant of the plan's
environment, the local keys are a `collArrayToSet` under it, and the join is
an `IndexedLoopJoin` over an index whose collation is the query's (seeking
with `collKs`, KeyStrings of the strings' collation keys) or else a
`HashJoin` whose key sets are a `collAddToSet`. A foreign collection with a
default collation no longer keeps the `$lookup` classic.

#### Fixed

- `explain` of a `$lookup` under a collation matches mongod 8.2.11's whole
  `queryPlanner`, `executionStats` and `allPlansExecution` replies, where it
  reported a classic `$cursor` and `$lookup` before.

Fixes RM-839 (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_under_a_collation_is_explained_as_sbe),
pinned by tests/mongod_live/test_lookup_collation.py::test_a_lookup_under_a_collation_is_explained_as_mongod_does.
Files RM-859: a nested loop join under a collation is still classic.
