### Rust MongoDB server: a `distinct` tries an `$or` beside its other clauses

A `distinct` whose query holds an `$or` beside an indexed predicate now
tries reading the `$or` branch by branch against the single-index plans, as
mongod 8.2 does, instead of reading only the other predicate's index.

#### Fixed

- `distinct("b", {$or: [{b: 3, a: 1}, {a: 2, b: 4}], $expr: {$gt: ["$b",
  0]}})` over `a_1` and `b_1` reads the `$or`'s branches (200 keys), not
  the `$expr`'s range of `b_1` (900), and one whose `$expr` fails does so in
  the multiplanner's trial, with its message.

Fixes RM-974 (tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_distinct_tries_an_or_beside_an_expr, tests/backlog/test_rm_found_2026_12_01_rm937.py::test_a_distinct_beside_a_contained_or_fails_in_its_trial)
