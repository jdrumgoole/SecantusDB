### `$planCacheStats` sizes an entry with an `$or` its winner does not read

The Rust MongoDB server now reports `estimatedSizeBytes`, as mongod 8.2.11
does on macOS arm64, for a plan cache entry that holds an `$or` or `$nor`
while its winner reads another clause's index.

#### Fixed

- `{$or: [{a: 3, b: 5}, {c: 5}], d: null}` read from `d_1` lists
  `estimatedSizeBytes: 9150`; it was left out. Nested `$or`s and a `$nor`
  over a conjunction are sized too.
- An `$elemMatch` over an `$or` or a `$nor` was sized 160 bytes short (3496
  for mongod's 3656).

Fixes RM-694 in part (tests/backlog/test_rm_found_2026_11_08_rm341.py::test_an_or_the_winner_does_not_read_reports_its_size)
