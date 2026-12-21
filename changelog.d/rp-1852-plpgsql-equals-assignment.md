### PL/pgSQL assigns with `=` as with `:=`

A PL/pgSQL assignment written `x = 5` (or `new.a = 42` in a trigger) was
evaluated as the comparison and its boolean assigned. PostgreSQL's
`assign_operator` takes either spelling, and so does the Rust PostgreSQL
server now.

#### Fixed

- `x = 5` assigns 5 to `x`, and a trigger's `new.a = 42` sets `a`.
  Fixes RP-1852 (tests/backlog/test_rp_found_rp1376.py::test_plpgsql_assignment_with_equals)
