### Rust PG server: a catalog function's untyped literal is read by its parameter's type

An untyped string literal given to a catalog function (a `pg_*` function,
`col_description`, `format_type` and the other catalog readers) now takes
the type of the parameter of the overload PostgreSQL resolves the call to,
as it already did for every other built-in. A literal the type's input
function refuses is 22P02 at the literal, and a call whose literals leave
two overloads equally good is 42725, as on PostgreSQL 15.20.

#### Fixed

- `col_description('1259', 'x')` is 22P02 `invalid input syntax for type
  integer: "x"`, and `pg_get_indexdef('2662', 0, 'x')` 22P02 for type
  boolean, each at the literal, where the server answered NULL and the
  index's definition. `pg_size_pretty('5')` and
  `pg_get_viewdef('abc', null)` are 42725 `is not unique`, where they
  answered. Overload resolution no longer passes over the catalog
  functions, whose catalog columns' types now match PostgreSQL's.
- The check of a LANGUAGE sql function's body at CREATE reads a string
  literal passed to a function with the input function of the parameter
  it is given to: `select abs('x')::int` is 22P02 for type double
  precision at the literal. An undeclared `$n` passed to a built-in takes
  that parameter's type the same way (`abs($1)` is `float8`).

Fixes RP-1534 (tests/backlog/test_rp_oid_literal.py::test_a_literal_for_a_parameter_of_another_type_is_coerced, tests/backlog/test_rp_oid_literal.py::test_a_function_body_reads_a_literal_argument)
