### Rust PG server: `CREATE TYPE` finds schema-qualified I/O functions

`CREATE TYPE s.sh (input = s.sh_in, output = s.sh_out, like = int4)` was
42883 `function s.sh_in(cstring) does not exist`: the planner kept only the
last part of a qualified support-function name, and the lookup matched by
bare name. A `LANGUAGE internal` function is now also keyed in its schema,
so `s.f` and `public.f` no longer share a catalog entry. PostgreSQL 15
completes the shell.

#### Fixed

- `CREATE TYPE` completes a shell from schema-qualified I/O functions.
  Fixes RP-1942 (tests/backlog/test_rp_found_rp1399.py::test_shell_completed_with_qualified_io_functions)
