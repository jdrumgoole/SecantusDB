### Rust MongoDB server: a projected find with a skip and a limit explains as SBE

Under `queryFramework: "sbe"`, an unsorted `find` with a simple projection
and both a skip and a limit is now explained as the slot program mongod
8.2.11 runs. Before, it was explained in the classic shape.

#### Fixed

- The plan is a `limit` over a `project` over a `limitskip`, with the skip's
  slot first, then the projection's, then the limit's, as mongod builds it.
  This closes part of RM-543.

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_find_in_and_projection_are_mongods)
