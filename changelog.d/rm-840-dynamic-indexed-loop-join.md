### A `$lookup` mongod joins by a dynamic indexed loop is explained as SBE

When the only index leading with a `$lookup`'s foreign field has a collation
the query lacks and no hash join is possible (`allowDiskUse: false`, or a
foreign collection past 10,000 documents), mongod 8.2 joins by
`DynamicIndexedLoopJoin`: it seeks the index for a local row whose keys hold
no string, object or array, and scans the foreign collection for any other.
`secantusd-mdb` now builds that plan and explains it as mongod does, its
`queryPlan`, `slotBasedPlan` and execution statistics included.

#### Fixed

- `explain` of such a `$lookup` was a classic `$cursor` and `$lookup`; it is
  now SBE's `EQ_LOOKUP` with strategy `DynamicIndexedLoopJoin`. A `branch`
  stage's multi-slot lists in `slotBasedPlan` now print with commas, as
  mongod prints them. A dynamic join under a command collation stays open.

Fixes RM-840 in part (tests/backlog/test_rm_lookup_sbe.py::test_a_collated_index_without_a_hash_join_is_a_dynamic_indexed_loop_join, tests/mongod_live/test_lookup_dynamic_indexed_loop_join.py)
