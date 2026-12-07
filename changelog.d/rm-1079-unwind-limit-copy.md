### A `$limit` is copied ahead of an `$unwind` behind a smaller `$limit`

The Rust MongoDB server's `explain` now lists the copy of a `$limit` ahead of an
`$unwind` that keeps every document even when a smaller `$limit` already stands
further ahead, as mongod 8.2 does: only the `$unwind`'s own earlier copy stops it.

#### Fixed

- `[$group, {$limit: 20}, $addFields, $unwind, {$limit: 50}]` is listed as
  `[{$limit: 20}, $addFields, {$limit: 50}, $unwind, {$limit: 50}]`.

Fixes RM-1079 (tests/backlog/test_rm_found_2026_12_02_rm903.py::test_a_limit_is_copied_ahead_of_an_unwind_behind_a_smaller_one)
