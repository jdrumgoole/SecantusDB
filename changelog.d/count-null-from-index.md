### Rust MongoDB server: a count takes null from the index, as mongod's does

A read that needs no field of its documents lets an index's null keys
decide a null predicate, as mongod 8.2.11 does: a `count`, and now also a
`count` on a view and a pipeline whose group reads no field. They are
rechecked against the document only on a dotted path through an array.

#### Fixed

- `explain` of `count` on a view, and of a `$count` pipeline, leaves
  `{b: null}` and `{b: {$in: [1, null]}}` out of the `FETCH` filter when
  the index decides them.
  Fixes RM-862
  (tests/backlog/test_rm_found_2026_11_29_rm831.py::test_count_drops_a_null_in_from_the_fetch_filter).
- `count` of null over a multikey index, and of `$gte` / `$lte` null, is
  answered from the index's keys without fetching the documents.
  Fixes RM-994
  (tests/backlog/test_rm_found_2026_12_01_rm909.py::test_a_count_of_null_over_a_multikey_index_fetches_nothing)
  and RM-1020
  (tests/backlog/test_rm_found_2026_12_01_rm862.py::test_count_takes_null_from_the_index).
- `explain` of a `$count` over several points of an index (`{$in: [1,
  2]}`) is mongod's slot-based plan, a `GROUP` over a bare `IXSCAN`.
  Fixes RM-1021
  (tests/backlog/test_rm_found_2026_12_01_rm862.py::test_count_stage_over_several_points_is_a_bare_ixscan).
