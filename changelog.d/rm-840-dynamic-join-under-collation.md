### A `$lookup` joined by a dynamic indexed loop under a query collation is explained as SBE

When the command carries a collation (or the local collection has a default
one), the only index on the foreign field has a different collation (or
none), and no hash join is possible, mongod 8.2.11 joins by
`DynamicIndexedLoopJoin`. The Rust MongoDB server now explains and runs that
`$lookup` the same way instead of as a classic `$cursor` and `$lookup`. Its
seeks are the same uncollated KeyStrings as without a collation, because the
plan's branch seeks only key sets that no collation changes.

#### Fixed

- Fixes RM-840, in part (tests/backlog/test_rm_lookup_sbe.py::test_a_dynamic_indexed_loop_join_under_a_query_collation_is_explained_as_sbe),
  pinned by tests/mongod_live/test_lookup_dynamic_indexed_loop_join.py::test_a_dynamic_indexed_loop_join_under_a_query_collation.
  The hashed-index and decimal-key cases stay open under RM-840.
