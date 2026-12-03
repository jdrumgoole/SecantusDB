### A SQL function cannot take or return a shell type

The Rust PostgreSQL server let a `LANGUAGE sql` function take a shell type
(made by `CREATE TYPE name` with no definition) as a parameter or return
one. PostgreSQL refuses both: a shell has no representation a SQL function
could pass or return.

#### Fixed

- `secantus-pgplan`: CREATE FUNCTION and CREATE PROCEDURE in `LANGUAGE sql`
  refuse a shell parameter, whatever its mode, with 42P13 `SQL function
  cannot accept shell type s.c`, and a shell result with 42P13 `SQL function
  cannot return shell type s.c`. Each parameter is checked where it stands,
  as `interpret_function_parameter_list` does: a missing type before it is
  42704, and a missing result type after it is never looked up. The type is
  named as the statement wrote it, so a bare name the search path resolves
  stays bare.
- `secantus-pgplan`: a shell's array (`s.c[]`) as a routine's parameter or
  result type, in SQL or PL/pgSQL, is 42704 `type s.c[] does not exist`. A
  shell has no array type.

Fixes RP-1378 (tests/backlog/test_rp_found_rp1220.py::test_sql_function_refuses_a_shell_parameter)
Fixes RP-1861 (tests/backlog/test_rp_found_rp1220.py::test_sql_function_refuses_a_shell_result)
Fixes RP-1862 (tests/backlog/test_rp_found_rp1220.py::test_a_shells_array_is_no_routine_type)
