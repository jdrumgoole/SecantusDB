### Rust PG server: `pg_stat_activity` lists the server's background processes

A PostgreSQL 15 server lists five processes in `pg_stat_activity` that are
no client's: the checkpointer, the background writer, the walwriter, the
autovacuum launcher and the logical replication launcher, each with no
database, waiting at its main loop. Monitoring queries that group by
`backend_type`, or count a server's processes with
`pg_stat_get_db_numbackends(0)`, saw none of them on `secantusd-pg`, whose
view held client backends alone and whose count was 1.

#### Fixed

- Each background process has its status entry, registered as the server
  starts and before it accepts a client (so its pid comes before any
  client's), and removed as it stops. The checkpointer and both launchers
  are threads of the server; the background writer's and the walwriter's
  work is done by WiredTiger's eviction and log threads. Each row matches
  PostgreSQL 15.20's: no database, no user but the logical replication
  launcher's (the bootstrap superuser), an empty application name and
  query, no state, an `Activity` wait event (`CheckpointerMain`,
  `BgWriterHibernate`, `WalWriterMain`, `AutoVacuumMain`,
  `LogicalLauncherMain`), and the launchers ahead of the client backends
  in an unordered read, the auxiliary processes after them.
- The autovacuum launcher is listed while the server's configuration has
  `autovacuum` and `track_counts` on (`AutoVacuumingActive`), so a reload
  that turns `autovacuum` off removes its row and one that turns it on
  brings the row back; the logical replication launcher is absent when
  `max_logical_replication_workers` is 0.
- `pg_stat_get_db_numbackends(0)` counts the background processes (5 on a
  default server) instead of the logical replication launcher's statistics
  entry alone.
- A background process's pid is drawn from the client backends' sequence,
  so no client is ever given one, and `pg_cancel_backend` /
  `pg_terminate_backend` of an auxiliary process answers false with "PID n
  is not a PostgreSQL backend process", as PostgreSQL does.
- Fixes RP-1141 (tests/backlog/test_rp_catalog_reads.py::test_pg_stat_activity_lists_the_background_processes)

#### Known gaps

- A superuser's cancel or terminate of either launcher answers false here,
  where PostgreSQL signals it (and starts a terminated one again under a
  new pid): filed as RP-1323
  (tests/backlog/test_rp_catalog_reads.py::test_a_superuser_signals_the_launchers).
