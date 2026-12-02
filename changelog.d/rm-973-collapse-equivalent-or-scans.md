### An `$or` whose branches read one index the same way is one scan

The Rust MongoDB server now collapses neighbouring `$or` branches that scan
the same index between the same bounds into one scan, under a FETCH that
filters the `$or` of their filters, as mongod 8.2's `collapseEquivalentScans`
does. `{$or: [{b: 3, a: 1}, {a: 2, b: 4}], $expr: {$gt: ["$b", 4]}}` over
`a_1` and `b_1` now plans and names `IXSCAN { b: 1 }` once, not twice.

#### Fixed

- Fixes RM-973 (tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_contained_or_branch_an_expr_empties_names_one_scan)
