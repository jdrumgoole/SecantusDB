### Rust PostgreSQL server: a PL/pgSQL parameter of a schema-qualified type keeps its argument

A PL/pgSQL function or procedure with a parameter of a type outside
`public` read that parameter as NULL, and its argument went to the
parameter after it. libpg_query has no catalog, and compiles any type of
two name parts as a record, which no argument was bound to. It happened
to a plain `low.t` as well as to a quoted `"S1"."T"`, whose name was also
folded. The parameter is now the variable of its own type that PostgreSQL
makes, and the CONTEXT line names that type.

A bare `RETURN NEXT` in a function with OUT parameters, or one that
`RETURNS TABLE`, now returns a row. It returned none, so such a function
always answered an empty result.

#### Fixed

- `secantus-pg`: a parameter of a schema-qualified type, or of one whose
  name needs quotes (mixed case, a space, a bracket, a reserved word),
  keeps its argument and its type, in every parameter mode, and so does
  a variable declared `%TYPE` of it. Fixes RP-1233
  (tests/backlog/test_rp_found_rp1090.py::test_a_quoted_qualified_parameter_type_keeps_its_argument,
  tests/backlog/test_rp_found_rp1233.py::test_a_qualified_parameter_type_keeps_its_argument).
- `secantus-pg`: a parameter name that needs quotes (`"MyArg"`,
  `"order"`, `"a b"`, `"q""q"`) is found in the body, and CREATE accepts
  it. Fixes RP-1477
  (tests/backlog/test_rp_found_rp1233.py::test_a_parameter_name_that_needs_quotes).
- `secantus-pg`: a PL/pgSQL parameter or variable of type `"char"` is
  `"char"`, not `character`. Fixes RP-1478
  (tests/backlog/test_rp_found_rp1233.py::test_the_one_byte_char_is_not_character).
- `secantus-pg`: a bare `RETURN NEXT` returns the OUT parameters, or the
  TABLE's columns, as a row. Fixes RP-1479
  (tests/backlog/test_rp_found_rp1233.py::test_a_bare_return_next_returns_the_out_parameters).
