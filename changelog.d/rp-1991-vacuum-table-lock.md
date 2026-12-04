### Rust PG server: VACUUM and ANALYZE lock their table, and a DROP waits for autovacuum

`VACUUM` and `ANALYZE` take SHARE UPDATE EXCLUSIVE on each table they name
(ACCESS EXCLUSIVE for `VACUUM FULL`), as PostgreSQL's do, and an autovacuum
worker holds it while it works on a table.

#### Fixed

- VACUUM and ANALYZE took no table lock. A `DROP TABLE` ran from under
  another session's open `ANALYZE`, and beside an autovacuum worker an
  autocommit `DROP TABLE` could fail with 40001 ("could not serialize
  access due to concurrent update"), where PostgreSQL's waits. A session
  that has waited `deadlock_timeout` on a lock an autovacuum worker holds
  now cancels the worker ("canceling autovacuum task"), as PostgreSQL's
  `ProcSleep` does. Fixes RP-1991
  (`tests/backlog/test_rp_vacuum_locks.py::test_a_drop_waits_for_an_open_analyze`).
