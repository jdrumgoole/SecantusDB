### A value `$elemMatch` with `$exists: false` no longer reads a sparse index

The Rust MongoDB server planned `{c: {$elemMatch: {$exists: false, $gt: 0}}}`
as an index scan over a sparse `c_1`, using the bounds of the children it
could serve and dropping the rest. mongod tags a value `$elemMatch` only
when every child is compatible with the index, so it scans the collection.

#### Fixed

- A value `$elemMatch` uses an index only when every child can be served
  by it; `$exists: false` counts as the negation it is.
  Fixes RM-1024 (tests/backlog/test_rm_found_2026_12_01_rm845.py::test_a_negated_exists_in_an_elem_match_skips_a_sparse_index)
