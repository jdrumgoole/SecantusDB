### Rust MongoDB server: a `$lookup` after a `$project` is explained as SBE

A `$lookup` on join fields behind a `$project` that keeps or computes
fields is now explained with the slot-based plan mongod 8.2.11 runs, and
its `executionStats`.

#### Fixed

- The `$project` is built under the join as a `find`'s projection is, with
  its filter, skip, limit and sort. An exclusion and a covered projection
  are still explained as classic.
- A join over a sort on a path, or over a sort with a skip and a limit,
  numbers its frames after the sort's.

Fixes part of RM-827 (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_after_a_project_is_explained_as_sbe,
tests/backlog/test_rm_lookup_sbe.py::test_a_join_over_a_paged_sort_numbers_its_frames_as_mongod).
