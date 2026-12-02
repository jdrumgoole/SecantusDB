### Rust PostgreSQL server: a type with a dot in its name works in PL/pgSQL and prints whole

A PL/pgSQL function that used a type with a dot in its own name, such as
`public."do.t"`, failed with `schema "do" does not exist` wherever the
type appeared: a parameter, an array of it, a DECLARE, a TABLE column, an
OUT parameter. The catalog keys a `public` type by its bare name and
another schema's as `schema.name`, so the key `do.t` read back as schema
`do`'s type `t`. A key is now split against the schemas there are, and the
interpreter's casts name the type qualified by its own schema, so another
schema's type of the same name earlier on the search path is not taken
for it either.

`pg_typeof`, `format_type` and `::regtype::text` printed such a type split
at the dot (`"do".t`, or `s.a.b` for `s."a.b"`). They now print it as
PostgreSQL does: `"do.t"`, and `s."a.b"`.

#### Fixed

- `secantus-pg`: a PL/pgSQL parameter, variable, TABLE column or OUT
  parameter of a type with a dot in its name holds its value, and a
  DECLARE may name such a type qualified by `public`. Fixes RP-1473
  (tests/backlog/test_rp_found_rp1233.py::test_a_dot_in_a_parameter_type_name,
  tests/backlog/test_rp_found_rp1233.py::test_a_dot_in_a_type_name_wherever_plpgsql_declares_it).
- `secantus-pgplan`: `pg_typeof`, `format_type` and `::regtype::text`
  print a type with a dot in its name whole, schema-qualified only when
  it is not visible. Fixes RP-1789
  (tests/backlog/test_rp_found_rp1233.py::test_a_dot_in_a_type_name_prints_whole).
