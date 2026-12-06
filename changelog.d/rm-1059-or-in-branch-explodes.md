### Rust MongoDB server: an `$or` branch with an `$in` is exploded for the sort

A sorted rooted `$or` whose branch scans a few points ahead of the sort
field now plans as mongod 8.2.11 does: the branch is exploded into a scan
per point, merged with the other branches in one `SORT_MERGE`, instead of
an `OR` under a blocking `SORT`. The documents come back in mongod's order.

#### Fixed

- `{$or: [{a: {$in: [1, 2]}}, {c: 1}]}` sorted on `b` over `a_1_b_1` and
  `c_1_b_1` merges three scans, each walked in the sort's direction, a
  branch's FETCH copied over each of its scans; the scans of every branch
  count together against mongod's cap of 200.

Fixes RM-1059 (tests/backlog/test_rm_found_2026_12_01_rm913.py::test_an_in_branch_of_an_or_is_exploded_for_the_sort, tests/backlog/test_rm_found_2026_12_01_rm913.py::test_an_or_branch_explodes_as_mongod_does)
