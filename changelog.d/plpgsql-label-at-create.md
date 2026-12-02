### The PostgreSQL server labels a PL/pgSQL function when CREATE FUNCTION compiles it

PostgreSQL compiles a PL/pgSQL function when CREATE FUNCTION validates it,
and the session keeps that compile. The name in an error's or notice's
`CONTEXT` line (`PL/pgSQL function f(ty) line 1 at RAISE`) is fixed then,
under the search path of the CREATE. `secantusd-pg` compiled at the first
call instead, so a session that made a function in a schema on its path
and then moved its path got the function's name qualified, as PostgreSQL
would give it to a different session.

#### Fixed

- `secantus-pg`: CREATE FUNCTION and CREATE PROCEDURE with
  `check_function_bodies` on enter the routine's label in the session's
  compile cache, which a call reuses while the routine's catalog row
  stands. As in PostgreSQL, a trigger function, or a routine with a
  collatable or polymorphic input, does not reuse it: those compile at
  the first call.
- Fixes RP-1234 (`tests/backlog/test_rp_found_rp1090.py::test_a_label_is_fixed_when_create_function_validates_it`,
  `test_a_call_reuses_the_validators_compile_only_under_its_key`,
  `test_a_trigger_function_compiles_at_its_first_firing`).
- Files RP-1779: the session's compile cache is keyed by the routine alone,
  not by the trigger, input collation and resolved polymorphic types
  PostgreSQL keys it by.
