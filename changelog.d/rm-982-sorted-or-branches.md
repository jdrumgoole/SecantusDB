### Rust MongoDB server: a sorted `$or`'s branches are planned with its sort

The subplanner now plans, tries and caches each branch of a rooted `$or`
with the query's sort, as mongod 8.2 does, so a branch picks the index
mongod picks and its plan-cache entry carries mongod's `queryHash` and
`createdFromQuery.sort`.

#### Fixed

- With indexes of `x` and `y`, `{$or: [{x: 1}, {x: 8, y: 1}]}` sorted by
  `y` read `x_1` for its second branch where mongod reads `y_1`, and its
  branches were cached under no sort.
  Fixes RM-982 (tests/backlog/test_rm_found_rm917.py::test_a_sorted_ors_branch_reads_mongods_index,
  tests/backlog/test_rm_found_rm917.py::test_a_sorted_ors_branches_are_cached_with_its_sort)
- `{$or: [{a: 2, b: {$lt: 5}, $expr: ...}, {a: 1, b: 5}]}` sorted by an
  unindexed `c` read its first branch through `a_1` where mongod reads `b_1`,
  from the same cause.
  Fixes RM-971 (tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_sorted_or_with_an_expr_reads_the_index_mongod_does)
