### A PL/pgSQL function casts its RETURN value to its result type

`secantusd-pg` now casts the value a PL/pgSQL `RETURN <expr>` gives to the
function's declared result type as the function exits, as PostgreSQL 15
does (`exec_cast_value`, by the assignment rule). So a boolean returned as
`text` is `true` rather than `t`, and one returned as `integer` is an error,
as on PostgreSQL, rather than `1`.

#### Fixed

- `return x is null` in a `returns text` or `returns varchar` function gave
  `t`, the boolean's output text; it is now `true`, from the cast to text.
- A RETURN value with no implicit or assignment cast to the result type
  reaches it by I/O conversion: `return true` from a `returns int` function
  is 22P02 `invalid input syntax for type integer: "t"`, with PostgreSQL's
  `while casting return value to function's return type` CONTEXT frame. It
  was `1`. The cast runs after the body exits, so an EXCEPTION clause around
  the RETURN does not catch its error. A domain result type's constraints
  report under the same frame.
- `false::name` gave `false` and `'1.2.3.4'::inet::name` kept the `/32`:
  `pg_cast` reaches `name` only from the string types, so both now use the
  type's output text (`f`, `1.2.3.4`).
- Fixes RP-1476 (`tests/backlog/test_rp_found_rp1233.py::test_a_boolean_returned_as_text`,
  `test_a_boolean_returned_as_integer`).
- Fixes RP-1802 (`tests/backlog/test_rp_found_rp1233.py::test_a_boolean_cast_to_name`).
