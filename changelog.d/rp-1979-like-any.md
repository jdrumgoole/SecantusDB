### `LIKE ANY` and `LIKE ALL` answer

`x LIKE ANY (...)`, `ILIKE ANY`, `NOT LIKE ALL` and the `~~` family with
ANY / ALL over an array or a subquery now match each element as PostgreSQL
does, where the Rust PostgreSQL server raised 42883 `operator does not
exist: text ~~ text`.

#### Fixed

- Fixes RP-1979 (tests/backlog/test_rp_nonnullable.py::test_like_any)
