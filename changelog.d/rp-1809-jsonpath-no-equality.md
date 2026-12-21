### `jsonpath` has no comparison operators

`'$.a'::jsonpath = '$.b'` compared the paths' text and answered false; PostgreSQL has no comparison, arithmetic or concatenation operator for `jsonpath`, and now so does the Rust PostgreSQL server.

#### Fixed

- `jsonpath = unknown` (and `<>`, `<`, `+`, `||` and their kin with a `jsonpath` side) is 42883 "operator does not exist: jsonpath = unknown" at the operator, as on PostgreSQL 15.
  Fixes RP-1809 (tests/backlog/test_rp_jsonpath_input_errors.py::test_jsonpath_has_no_equality_operator)
