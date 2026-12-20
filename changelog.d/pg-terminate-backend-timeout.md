### Rust PostgreSQL server: `pg_terminate_backend` honours its timeout

`pg_terminate_backend(pid, timeout)` now behaves as PostgreSQL's does. A
negative timeout is refused before anything is signalled, so the target
session lives on. A positive one waits until the target has exited and
answers true. If the time runs out first, the answer is false with a
WARNING. The server used to read only the PID: `pg_terminate_backend(pid,
-1)` ended the session, and a positive timeout returned at once.

A terminated backend now also leaves the proc array as soon as it has sent
its FATAL, as a PostgreSQL backend exits. Until now it stayed listed in
`pg_stat_activity` until its client hung up, or for up to five seconds.

#### Fixed

- `secantus-pgplan`: the call's arguments are taken by position or by name
  (`pid`, `timeout`) and checked against the declared `integer` and
  `bigint`. A call no overload takes is 42883 naming its argument types, as
  `func_get_detail` reports it. A NULL argument answers NULL without
  signalling, because the function is STRICT. The same resolution runs
  when the call is answered over rows or inside an expression, so a call
  no overload takes is never a signal there either.
- `secantus-pg`: the executor refuses a negative timeout with 22003, then
  signals. For a positive timeout it runs `pg_wait_until_termination`: it
  checks whether the process still exists in steps of at most 100 ms, a
  cancel or `statement_timeout` ends the wait, and running out of time gives
  the WARNING `backend with PID n did not terminate within t milliseconds`.
- `secantus-pgwire`: after a `pg_terminate_backend` FATAL, the
  connection's handlers are dropped (the backend exits) before the
  lingering close that lets the client read it. An ordinary close keeps
  its handlers through the linger, as before.

Fixes RP-1537 (tests/backlog/test_rp_catalog_reads.py::test_a_negative_terminate_timeout_is_refused,
tests/backlog/test_rp_catalog_reads.py::test_a_terminate_timeout_waits_for_the_exit,
tests/backlog/test_rp_catalog_reads.py::test_a_terminate_call_is_resolved_by_its_argument_types,
tests/backlog/test_rp_catalog_reads.py::test_a_terminate_call_over_rows_is_resolved_by_its_argument_types)

Fixes RP-2005 (tests/backlog/test_rp_catalog_reads.py::test_a_terminated_backend_leaves_at_once)
