### `$planCacheStats` sizes an `$or` entry whose branch's index holds several predicates

The Rust MongoDB server now reports `estimatedSizeBytes`, as mongod 8.2.11
does on macOS arm64, for more plan cache entries whose winner reads an `$or`
branch by branch.

#### Fixed

- A branch with several predicates on its index is sized, over multikey
  indexes too: 9026 for `{$or: [{a: 3, b: 5}, {c: 5}], e: null}` read from
  `a_1_b_1` and `c_1`. The field was left out.
- So is a branch holding an `$or` or `$nor` no index answers, and one that
  several of the scanned indexes could have answered.
- An object-form `$elemMatch` pushed into a branch was sized 164 bytes short
  (10564 for mongod's 10728).

Fixes RM-694 (tests/backlog/test_rm_found_2026_11_29_rm694.py::test_an_or_branch_with_several_indexed_predicates_reports_its_size,
tests/backlog/test_rm_found_2026_11_29_rm694.py::test_more_or_branch_shapes_report_their_size)
