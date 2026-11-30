### A `$lookup` over a sorting, compound or multikey index is explained as SBE

`explain` of an `aggregate` on the Rust MongoDB server now lists the plan
mongod 8.2.11 builds for a `$lookup` whose query reads a compound or
multikey index, or an index that gives its sort, forward or backward, with
mongod's slot-based plan text and `executionStats`. A `find` under
`queryFramework: "sbe"` over a compound or multikey index gets the same
index scan.

#### Fixed

- A `$lookup` over a sort an index serves, over a compound index and over a
  multikey index is no longer explained as a classic `$cursor` and
  `$lookup`; a multikey scan shows its `unique_roaring` stage.
- A `find` in SBE over a compound or multikey index is no longer explained
  in the classic shape.
- Slot-based plan text shortens a list of more than eight seek intervals
  and a seek key of more than 80 bytes as mongod does, and the `keySlot` of
  a `unique_roaring` stage is an int64.

- Fixes RM-827 in part (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_over_a_sorting_compound_or_multikey_index_is_explained_as_sbe, tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_prints_many_seeks_and_long_keys_as_mongod, tests/mongod_live/test_sbe_find_explain.py::test_sbe_find_over_a_compound_or_multikey_index_matches_mongod); the item stays open for the other stages beside a `$lookup`.
