### Rust MongoDB server: a rooted `$or` read through one scan filters its branches in their own order

A rooted `$or` whose branches share an index and its bounds is planned, as
mongod 8.2 plans it, as one index scan under a FETCH that tests the `$or`
of what each branch leaves; the FETCH's `$or` now keeps the branches in the
order they were written, as mongod's does, where this server sorted them.

#### Fixed

- Fixes RM-1031 (tests/backlog/test_rm_found_2026_12_01_rm937.py::test_a_rooted_or_of_one_index_with_an_expr_is_one_scan, tests/backlog/test_rm_found_2026_12_01_rm937.py::test_a_rooted_or_of_one_index_runs_its_expr_where_mongod_does)
