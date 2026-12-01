### PostgreSQL server: a superuser can signal the launchers, and only permitted roles can signal a session

`pg_cancel_backend` and `pg_terminate_backend` now reach the autovacuum
launcher and the logical replication launcher, as they do in PostgreSQL. A
terminated autovacuum launcher is replaced at once under a new pid, and a
worker it had started runs on. A cancelled or terminated logical replication
launcher writes its pending statistics, exits, and is started again five
seconds later.

Both functions now check who is calling. Before, any role could cancel or
terminate any session, a superuser's included. Now only a superuser may
signal a superuser's session or a launcher. Any other session may be
signalled by its own role, a member of that role, or a member of
`pg_signal_backend`. Everyone else gets error 42501.

#### Fixed

- `secantus-pg`: a superuser's signal of either launcher answered false with
  "PID n is not a PostgreSQL backend process". Fixes RP-1323
  (tests/backlog/test_rp_catalog_reads.py::test_a_superuser_signals_the_launchers).
- `secantus-pg`: `pg_cancel_backend` and `pg_terminate_backend` made no
  permission check. Fixes RP-1538
  (tests/backlog/test_rp_catalog_reads.py::test_who_may_signal_a_backend).
- `secantus-pg`: the autovacuum launcher kept its pid and `backend_start`
  when a reload turned autovacuum off and another turned it on again. Fixes
  RP-1539
  (tests/backlog/test_rp_catalog_reads.py::test_autovacuum_turned_on_again_has_a_new_launcher).
