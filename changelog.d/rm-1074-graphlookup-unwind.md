### `explain` folds a `$graphLookup`'s `$unwind` into it

The Rust MongoDB server's `explain` now lists `[{$graphLookup: {..., as: "z"}}, {$unwind: "$z"}]` as one `$graphLookup` carrying `unwinding`, as mongod 8.2.11 does, the same way it already folded a `$lookup`'s.

#### Fixed

- Fixes RM-1074 (tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_graph_lookup_absorbs_the_unwind_of_its_as)
