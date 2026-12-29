### A FROM-less SELECT's LIMIT is a Limit node, and a LIMIT may hold a subquery

`EXPLAIN select 1 limit 1` printed the `Result` alone. PostgreSQL puts a
`Limit` over it wherever a LIMIT or an OFFSET is needed, priced from the
`Result`'s row; the PostgreSQL server's `EXPLAIN` now draws and prices it
the same way, with the InitPlans of the select list on the Limit and its
`Output` under VERBOSE, including inside a subquery drawn as an InitPlan.

A subquery in a LIMIT or an OFFSET, such as `select a from e order by a
limit (select 2)`, was refused with "argument of LIMIT must be type
bigint, not type text". It is now evaluated as the statement's other
subqueries are, and the statement answers as PostgreSQL does.

#### Fixed

- Fixes RP-2063 (`tests/backlog/test_rp_target_initplans.py::test_a_from_less_limit`,
  `tests/backlog/test_rp_fromless_limit.py`).
- A local test run longer than 90 minutes no longer loses its xdist workers
  as "node down: Not properly terminated". The suite's wedge watchdog was a
  deadline on the session's age, so every worker still holding the timer it
  armed at its first test hard-exited at 90 minutes while still passing
  tests. Outside CI it is now re-armed as each test starts and fires only
  when a worker has gone its test's own timeout plus a grace
  (`SECANTUS_HANG_IDLE_SECONDS`, 10 minutes) without starting another; CI's
  `SECANTUS_HANG_SECONDS` session deadline is unchanged
  (`tests/test_crash_stall_watchdog.py::test_a_session_longer_than_the_wedge_deadline_is_not_killed`,
  `::test_a_worker_that_stops_starting_tests_dies_naming_its_stack`).
