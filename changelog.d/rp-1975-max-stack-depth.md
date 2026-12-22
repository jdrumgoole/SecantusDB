### Rust PG server: recursion stops where `max_stack_depth` does

A recursive function now runs as deep as PostgreSQL 15.20 lets it at the
session's `max_stack_depth`, instead of stopping at a fixed 200 calls.

#### Fixed

- `select urec(2000)` on a recursive SQL function returned 54001; it now
  returns its answer, as PostgreSQL does at the default 2MB. Each call is
  charged the stack it takes in PostgreSQL 15.20, by language (SQL or
  PL/pgSQL, fitted to the deepest call it runs at 1MB, 2MB and 4MB), and
  the refusal carries PostgreSQL's `max_stack_depth` HINT. A deep
  recursion no longer overflows the server's own stack: each level keeps
  4 MiB of headroom.
- A recursive SQL function's error CONTEXT now carries PostgreSQL's
  frames: the planner does not inline a function inside its own inlining
  (`active_fns`), so every other level runs as itself with its
  `statement 1` frame, and the 54001 is raised `during inlining` inside
  the caller's `during startup`
  (tests/test_rust_pgserver_slice.py::test_a_recursive_sql_function_is_inlined_every_other_level).
  Fixes RP-1975 (tests/backlog/test_rp_nonnullable.py::test_a_sql_function_recursing_two_thousand_deep)
