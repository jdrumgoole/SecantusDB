### Rust PG server: a range's constructors keep the name and schema they were made with

`DefineRange` makes a range's two constructors and its multirange's three
in the range's schema, under the names the types have then; renaming or
moving either type leaves them. The server named them from the types'
current names and schema, so after `alter type s.r rename to r2` the call
`s.r(1, 3)` was 42883 and `s.r2(1, 3)` ran. The range's catalog row now
records the constructors' schema and names, as PostgreSQL 15.20 does.

#### Fixed

- Fixes RP-1858 (tests/backlog/test_rp_found_rp1377.py::test_range_constructors_keep_their_names),
  with tests/backlog/test_rp_found_rp1377.py::test_range_constructors_stay_in_their_schema
  for a moved range and a renamed multirange.
