### A covered `find` explains as SBE under `queryFramework: "sbe"`

Under a query setting of `queryFramework: "sbe"`, a `find` whose projection
an index covers is now explained, and run under `executionStats`, as the
slot-based plan mongod 8.2.11 builds for it, not in the classic shape.

#### Fixed

- A `PROJECTION_COVERED` over an `IXSCAN` is built as a `makeBsonObj` of
  the key fields its `ixseek` reads into slots, with no `seek`. It is built
  over single-field and compound indexes, read in either direction, over
  one interval or several points, with a skip, a limit or a sort the index
  gives. A blocking sort, a filter over the keys, or a computed field
  still explains in the classic shape.

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_covered_find_is_mongods)
