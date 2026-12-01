### The Rust PostgreSQL server: VACUUM, NOTIFY, savepoints and deferred constraints move the transaction state as PostgreSQL does

Four places where PostgreSQL 15.20 runs or ends a transaction and this
server did not now match it. Each shows in the `client_min_messages =
debug5` trace, and two change answers a client sees without it.

A deferred constraint is checked when its transaction commits. Before, a
statement outside a block checked it as the statement ended. So a
pipelined `INSERT` that broke a deferred foreign key failed at its own
Execute and took the rest of the pipeline with it. Now the statements
answer and the `Sync` reports the error, as in PostgreSQL.

`ANALYZE` of a partitioned table analyses its partitions too. Before, only
the parent got statistics, and each partition's `reltuples` stayed at -1.

#### Fixed

- `VACUUM`, and an `ANALYZE` of several tables outside a block, use
  transactions of their own (vacuum.c's `use_own_xacts`). The caller's
  transaction commits first. Each table's VACUUM, its toast table's VACUUM
  and its ANALYZE then run in one transaction apiece, and a last one is
  left for the caller to commit. Each has the xid and command ids
  PostgreSQL gives it, so `VACUUM FULL` and an `ANALYZE` that writes
  statistics consume an xid per table.
- A partitioned table brings its partitions as relations of the command
  (`expand_vacuum_rel`).
- A column list naming no column is refused when that table's ANALYZE
  runs, after the VACUUMs before it, not up front.
- `VACUUM (ANALYZE false)` and its kin read their value
  (`defGetBoolean`): an option written off was taken as on. A value that
  is not a Boolean is `42601`.
- `VACUUM (PROCESS_TOAST false)` skips the toast table's transaction, and
  with `FULL` it is refused: `0A000`, `PROCESS_TOAST required with VACUUM
  FULL`.
- A session that listens on any channel reads the notification queue in a
  transaction of its own after any transaction that notified commits
  (`ProcessIncomingNotify`), its own included, once it is outside a block.
- An aborted subtransaction's settings go back as it aborts
  (`AtEOSubXact_GUC`), level by level, so `client_min_messages` set inside
  a savepoint decides the abort's trace lines and the setting before it
  the cleanup's. After an error in a savepoint the settings are back at
  once, not at the `ROLLBACK TO`.
- A deferred constraint's failure comes after the commit's trace line, in
  the simple protocol and at an extended-protocol `Sync`.

Fixes RP-1421
(tests/backlog/test_rp_found_rp1230.py::test_a_command_with_transactions_of_its_own_traces_each,
tests/backlog/test_rp_found_rp1230.py::test_a_savepoints_settings_go_between_its_abort_and_cleanup,
and the five tests after them in that file).

Filed RP-1741: a database-wide `VACUUM` or `ANALYZE` still has no
transaction for each system catalog.
