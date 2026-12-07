### Rust MongoDB server: a `$multiply` projection explains and runs in SBE

A `find` under `queryFramework: "sbe"` whose projection computes a
`$multiply` of top-level fields and numbers now prints and runs mongod
8.2.11's slot program (a null check, an `isNumber` check and the product)
instead of the classic plan.

#### Fixed

- Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_find_in_and_projection_are_mongods)
