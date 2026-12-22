### A user function takes named arguments

The Rust PostgreSQL server now binds a call's named arguments to a user
function's parameter names, as PostgreSQL does (`MatchNamedCall`):
`unamed(x => 3)` runs, positional and named arguments mix, and parameters
left out take their declared defaults.

#### Fixed

- A call to a user function with a named argument (`f(x => 1)`) was
  0A000 `NamedArgExpr is not supported yet`; it is now placed by name, with
  defaults filled in, and a call no parameter list takes by name is 42883
  `function f(z => integer) does not exist`, as in PostgreSQL 15. A WHERE on
  such a call over an outer join's nullable side now reduces the join.

Fixes RP-1974 (tests/backlog/test_rp_nonnullable.py::test_a_user_function_called_with_named_arguments)
