### Rust PostgreSQL server: a call is looked up by the type of an expression argument

A catalog function given `upper('x')` or an `ARRAY[...]` constructor as an
argument now reports the missing overload as PostgreSQL does, instead of
handing the value to the function.

#### Fixed

- `pg_get_userbyid(upper('x'))` is 42883 `function pg_get_userbyid(text)
  does not exist` at the call, as on PostgreSQL 15.20; it was 22P02 for
  `"X"`. An untyped literal given to a function with a text overload and
  polymorphic ones (`upper`, `lower`) resolves to the text overload, as
  `func_select_candidate` prefers the string category, so the call's
  result type is known.
- `pg_get_userbyid(array[1])` is 42883 for `integer[]`; it was 0A000 `a
  cast of array to oid`. An `ARRAY[...]` argument is typed as its
  elements' common type's array when the call is looked up.

Fixes RP-1535 (tests/backlog/test_rp_oid_literal.py::test_an_expression_argument_is_looked_up_by_its_type)
