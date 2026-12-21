### CREATE OPERATOR checks its function's argument types

The Rust PostgreSQL server accepted a built-in operator function by name
alone, so `create operator #-# (leftarg = text, rightarg = text, function =
int4eq)` made an operator over a function that takes integers.

#### Fixed

- `CREATE OPERATOR` looks a built-in function up by the operand types, as
  PostgreSQL's `DefineOperator` does through `LookupFuncName`, and refuses a
  mismatch 42883 `function int4eq(text, text) does not exist`.

Fixes RP-1928 (tests/backlog/test_rp_found_rp1396.py::test_create_operator_checks_the_function_signature)
