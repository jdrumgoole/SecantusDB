### A `SORT_MERGE` of an `$or` reports the duplicates it tests

`explain` and the profiler said that merging an `$or`'s branches in a sort's
order tested nothing for a duplicate, unless an index was multikey.

#### Fixed

- A `SORT_MERGE` over an `$or`'s branches counts every result in
  `dupsTested`, and each repeat in `dupsDropped`, over any index, as `mongod`
  8.2.11 does. The scans an `$in` becomes are still tested only over a
  multikey index.
  Fixes RM-913 (`tests/backlog/test_rm_355_364.py::test_a_sort_merge_of_an_or_tests_for_duplicates`).
