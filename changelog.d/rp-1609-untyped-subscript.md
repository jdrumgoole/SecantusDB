### Rust PG server: an untyped literal is an array subscript

`arr['1']` now reads element 1, as PostgreSQL coerces an `unknown`
subscript to `integer`; `arr['x']` is 22P02 at the literal rather than
42804.

#### Fixed

- An untyped string literal used as an array subscript (or slice bound)
  is coerced to `integer` by its input function, and a subscript that
  will not coerce (`arr[txt]`) reports 42804 at the subscript.

Fixes RP-1609 (tests/backlog/test_rp_found_rp1352.py::test_an_untyped_literal_array_subscript)
