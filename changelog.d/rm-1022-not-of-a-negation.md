### Rust MongoDB server: `explain` prints the `$not` of a negation as a `$nor`

`parsedQuery` now prints `{c: {$not: {$ne: 3}}}` as `{$nor: [{c: {$not:
{$eq: 3}}}]}`, as mongod 8.2.11 does, and so the `$not` of a `$nin`, a `$not`
or a falsy `$exists`, and a `$nor` of one such clause. Inside a value
`$elemMatch` the `$not` of a `$ne` / `$nin` nests the `$not` of its `$eq` /
`$in`.

#### Fixed

- Fixes RM-1022 (tests/backlog/test_rm_found_2026_12_01_rm845.py::test_not_of_a_negation_prints_a_nor)
