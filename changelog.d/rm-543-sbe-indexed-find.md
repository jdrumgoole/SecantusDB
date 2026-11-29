### An index-served `find` explains as SBE under `queryFramework: "sbe"`

A `find` that an index serves, with no sort, skip, limit or projection,
now explains as the slot-based plan mongod 8.2.11 runs for it instead of
in the classic shape.

#### Fixed

- Under a `queryFramework: "sbe"` query setting, `explain` of an
  index-served `find` prints and runs mongod's `nlj` of an `ixseek` and a
  `limit 1` `seek` of each document, under a `filter` of what the index
  left of the query, with mongod's `executionStats`. A single-field index
  over one interval or several points is built.

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_indexed_find_is_mongods)
