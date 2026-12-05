### `explain` prints `$ne` and `$nin` in a value `$elemMatch` as mongod does

The Rust MongoDB server's `parsedQuery` now prints `{c: {$elemMatch: {$ne: 3}}}`
as `{c: {$elemMatch: {$not: {$eq: 3}}}}`, and a `$nin` as the `$not` of its
`$in` (an equality for one value, an `$alwaysFalse` for none), sorted among
the other operators as mongod 8.2.11 sorts them.

#### Fixed

- Fixes RM-1023 (tests/backlog/test_rm_found_2026_12_01_rm845.py::test_a_value_elem_match_prints_ne_as_its_not)
