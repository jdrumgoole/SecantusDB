### Two explicit collations conflict wherever they meet

The Rust PostgreSQL server now derives an expression's explicit collation
bottom-up, as PostgreSQL's `assign_collations_walker` does: a `COLLATE`
rises through `||`, a string function, a cast to a string type,
`COALESCE`, `CASE`, `NULLIF` and an array, and two different ones are
42P21 at the second clause wherever they meet, not only as the two
operands of one comparison.

#### Fixed

- `select 'a' collate "C" || 'b' collate "POSIX"` and `select ('a'
  collate "C" || 'x') < ('b' collate "POSIX")` are 42P21 at the second
  `COLLATE`, where they answered `ab` and `t`; a column DEFAULT, a
  generated column, an index expression, a partition key, a domain's
  CHECK and what ALTER TABLE adds are refused the same way (the last three
  with no position, as on PostgreSQL), where they were created.
  Fixes RP-1755 (tests/backlog/test_rp_found_rp1435.py::test_explicit_collations_conflict_below_an_operator,
  tests/backlog/test_rp_found_rp1435.py::test_a_stored_expressions_explicit_collations_conflict,
  tests/backlog/test_rp_found_rp1435.py::test_a_conflict_cooked_with_no_query_text_has_no_position)
