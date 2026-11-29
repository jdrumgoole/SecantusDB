### A `find` sorted on a path explains as SBE under `queryFramework: "sbe"`

Under a query setting of `queryFramework: "sbe"`, a `find` sorted on a
dotted path is now explained, and run under `executionStats`, as the
slot-based plan mongod 8.2.11 builds for it, not in the classic shape.

#### Fixed

- A sort key on a path is mongod's `traverseP` of each level below the
  root field, taking `getNonLeafSortKeyAsc` / `getNonLeafSortKeyDesc`
  over an array, with mongod's frame numbering and, beside other keys,
  its parallel-arrays check. It is built with a filter, a skip, a limit
  and a simple projection, as a top-level key is.

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_sorted_find_is_mongods)
