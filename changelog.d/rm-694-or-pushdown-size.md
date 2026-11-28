### `$planCacheStats` sizes an `$or` entry whose clause mongod pushes into the branches

A plan cache entry for `{$or: [{a: 3}, {b: 5}], c: {$lt: 3}}` read
through `a_1_c_1` and `b_1_c_1` now reports mongod 8.2.11's
`estimatedSizeBytes` (9729 on macOS arm64). Its `c` predicate carries
an `OrPushdownTag`, and the entry's index tree holds one `OrPushdown` per
destination branch: an index identifier, a position, a flag and a
one-step route.

#### Fixed

- `estimatedSizeBytes` was left out of an entry whose `OR` plan pushes
  an outer predicate into its branches.

Fixes RM-694 in part (tests/backlog/test_rm_found_2026_11_08_rm341.py::test_an_or_entry_with_or_pushdown_reports_its_size)
