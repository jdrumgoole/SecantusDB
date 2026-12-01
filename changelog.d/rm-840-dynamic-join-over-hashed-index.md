### `explain` of a `$lookup` joined by a dynamic indexed loop over a hashed index

mongod 8.2.11 joins by `DynamicIndexedLoopJoin` when the only index on the
foreign field is a hashed one with another collation than the query's and no
hash join is possible. The Rust MongoDB server now explains that join as
mongod does, down to its slots and statistics, and compares decimal join keys
with mongod too.

#### Fixed

- A `$lookup` over such a hashed index was explained as a classic stage.
- Under a query collation, the plan of an indexed loop join over a hashed
  index lacked the `collComparisonKey` projection mongod puts under
  `shardHash`, so its slots were numbered one too low and a stage was missing.

Fixes RM-840 (tests/backlog/test_rm_lookup_sbe.py::test_a_dynamic_indexed_loop_join_over_a_hashed_index_is_explained_as_sbe, tests/mongod_live/test_lookup_dynamic_indexed_loop_join.py)
