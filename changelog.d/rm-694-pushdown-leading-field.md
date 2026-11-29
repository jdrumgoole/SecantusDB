### `$planCacheStats` sizes an `$or` entry whose pushed clause is also a branch's leading field

The Rust MongoDB server now reports `estimatedSizeBytes` for an `$or` plan
cache entry when a clause beside the `$or` is pushed into a branch whose
index leads with that clause's path, as mongod 8.2.11 does.

#### Fixed

- `{$or: [{a: 3}, {c: 5}], c: {$lt: 3}}` over `a_1`, `a_1_c_1` and `c_1`
  lists `estimatedSizeBytes: 7061` on macOS arm64, as mongod does; it was
  left out.

Fixes RM-694 in part (tests/backlog/test_rm_found_2026_11_08_rm341.py::test_a_clause_pushed_onto_a_branchs_leading_field_reports_its_size)
