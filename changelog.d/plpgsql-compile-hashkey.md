### A PL/pgSQL compile is cached by `compute_function_hashkey`, not the routine alone

The Rust PostgreSQL server kept one compile of a PL/pgSQL routine per
session, so every call reused the CONTEXT label of the first. PostgreSQL
keys a compile by the routine and also the trigger that fires it, the
call's input collation and the types its polymorphic arguments resolve to,
and compiles afresh, under the search path of the moment, for each new key.

#### Fixed

- One trigger function behind two triggers, a `text` function called under
  `COLLATE "C"` after a default-collation call, and an `anyelement`
  function called with an enum after an int each compile and label anew;
  the compile CREATE FUNCTION makes is the one a call with the validator's
  key (no trigger, no input collation, `int4` for a polymorphic input)
  reuses.

Fixes RP-1779 (tests/backlog/test_rp_found_rp1234.py::test_each_compile_key_labels_its_own_compile)
