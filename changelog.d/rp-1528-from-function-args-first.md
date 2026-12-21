### A FROM function's unknown column is reported before an unknown function

The Rust PostgreSQL server now resolves a FROM function's arguments before
it looks the function up, as PostgreSQL's parse analysis does:
`select 1 from no_such_fn(y)` is 42703 `column "y" does not exist`, not
42883, and `select 1 from generate_series(1, y)` is 42703, not a 0A000
refusal.

#### Fixed

- Fixes RP-1528 (tests/backlog/test_rp_function_join_order.py::test_a_from_functions_arguments_are_resolved_first)
