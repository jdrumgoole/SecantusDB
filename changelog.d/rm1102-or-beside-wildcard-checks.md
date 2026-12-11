### A contained `$or` beside an indexed clause counts its interrupt checks in mongod's order

The slow-query line of a `find` such as `{$or: [{x: 3, y: 1}, {z: 0}], w: 1}` over a wildcard index and an index on `w` now carries mongod's `numInterruptChecks` whichever index was created first. mongod 8.2.11 builds the root's children by the lowest index each uses and gives the `AND` up at the first `$or` it cannot build, so the scan of the clause after it is never made (29 checks with `$**` first, 30 with `w_1` first); the port builds in that order too.

#### Fixed

- A contained `$or` of conjunctions beside a clause a plain index serves, with a wildcard index in the list, no longer prints no `numInterruptChecks`. Part of RM-1102 (`tests/backlog/test_rm_1102_unmodelled_checks.py::test_a_contained_or_of_conjunctions_beside_an_indexed_clause_counts_its_checks`). RM-1101's `$lookup` checks stay open, with the mechanism read from the source recorded in the item.
