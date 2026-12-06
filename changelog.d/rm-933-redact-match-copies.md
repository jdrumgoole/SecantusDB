### Rust MongoDB server: `explain` copies the `$match`es behind a `$redact` as mongod does

`explain` now lists the `$match` copies mongod's optimizer puts ahead of a
`$redact` pass by pass: a `$redact` with several `$match`es behind it gets
a copy of each run of them from the first, a copy ahead of a later
`$redact` stays apart until the next pass, and a joined `$and` takes in
the `$and`s it joins (measured on mongod 8.2.11).

#### Fixed

- Behind an `$addFields`, `[{$match: a}, {$match: b}, {$redact}, {$match: a}, {$match: b}]`
  lists `$and: [a, b, a, a, b]` ahead of the copy, as mongod does, not `[a, b, a]`.
  Fixes RM-933 (tests/backlog/test_rm_found_2026_11_30_rm360.py::test_matches_behind_a_redact_are_copied_as_mongod_copies_them,
  tests/backlog/test_rm_found_2026_11_30_rm360.py::test_redact_copies_in_each_shape)
