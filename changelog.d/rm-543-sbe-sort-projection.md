### A sorted, projected `find` explains as SBE under `queryFramework: "sbe"`

A `find` sorted on top-level fields with a simple projection of
top-level fields now explains as the slot program mongod 8.2.11 runs,
the projection where mongod's planner puts it: under the sort when the
sort has no limit and the projection keeps every sort key, over the sort
and its skip otherwise.

#### Fixed

- Explain of a sorted `find` with an inclusion or exclusion projection
  under `queryFramework: "sbe"` gave the classic shape.

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_sorted_find_is_mongods)
