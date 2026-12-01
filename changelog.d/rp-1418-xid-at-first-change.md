### A transaction takes its xid at its first change on the Rust PostgreSQL server

PostgreSQL gives a transaction its id at its first change, whatever that
changes, and none to a transaction that changes nothing. The Rust PostgreSQL
server gave one to row writes and to some DDL only, and to a write as the
statement started, so an `UPDATE` that matched no row had one too. It showed
in `pg_current_xact_id_if_assigned()`, `pg_locks` and the DEBUG5 trace.

The xid now comes where PostgreSQL's does: with the first row written or
locked, catalog row written, `ACCESS EXCLUSIVE` table lock taken or sequence
logged, at the subtransaction that made the change. Working it also turned
up `pg_backend_pid()` answering 0, or another session's pid, within an
expression.

#### Fixed

- `secantus-pg`: DDL of every kind, row locks, `ACCESS EXCLUSIVE` locks,
  `ANALYZE`, large objects, `nextval` and `setval` take an xid, and a write
  of no row takes none. An autovacuum's xid ends with it. Fixes RP-1418
  (tests/backlog/test_rp_found_rp1230.py::test_a_transaction_takes_its_xid_at_its_first_change,
  and the RP-1418 tests in tests/backlog/test_rp_found_rp1418.py).
- `secantus-pg`: a sequence's `log_cnt` counts the values already logged, as
  `nextval_internal` keeps it, instead of always being 0. It decides when
  `nextval` takes an xid. Fixes RP-1726
  (tests/backlog/test_rp_found_rp1418.py::test_a_sequence_shows_its_log_cnt).
- `secantus-pg`: `pg_locks` no longer shows the xid of a released savepoint.
  Fixes RP-1727
  (tests/backlog/test_rp_found_rp1418.py::test_a_released_savepoints_xid_is_unlocked).
- `secantus-pg`: in an expression, `pg_backend_pid()` and
  `inet_client_addr()` and its kin are the session's own on every server
  thread. They were set on the thread the connection started on alone.
  Fixes RP-1728
  (tests/backlog/test_rp_found_rp1418.py::test_a_session_knows_itself_on_every_thread).
- `secantus-storage`: a thread can observe the rows its writes touch
  (`with_write_observer`). Only the PostgreSQL server sets an observer.
