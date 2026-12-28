### A stopped database wakes in tens of milliseconds

A program that embeds either Rust server can now start it on an existing store
fast enough to do so when the first client arrives. Most of what an open cost
had nothing to do with the store. The write-ahead log was reserved to its full
size and read back several times, however little was in it, and the PostgreSQL
server built its system catalogs again in every process. Both can now be
avoided: `preallocate_log(false)` keeps the log as long as what was written to
it, and `prepare()` does a process's once-only work before it knows which store
it will serve.

Stopping is faster for every server, the two daemons included: background
threads are woken rather than waited for. `close()` stops a server and says
whether its store closed cleanly. Both servers can also serve a Unix socket the
caller has bound, so a client may connect before the server is running and be
answered once it is.

What happens after a crash is unchanged. A store that was not closed cleanly is
recovered and checked at the next open exactly as before.

#### Added

- `secantus-mdb` / `secantus-pg`: `prepare()`, `Builder::unix_listener` /
  `PgBuilder::unix_listener`, `preallocate_log`, `Server::close` /
  `PgServer::close` and `Error::Close`.
- `secantus-pg`: `ServerOptions::unix_listener`, `StoreOptions`,
  `open_storage_with` and `RunningPgServer::close`. On a Unix socket, `local`
  lines of a `pg_hba.conf` decide the login, TLS and GSS requests are refused,
  and the client's address is null, as on PostgreSQL.
- `secantus-storage`: `log_as_written`, `Storage::set_close_note` and
  `OpenRecord::close_note`.
- `cargo run --release --example wake` in either server's crate times an open,
  a first reply and a close.

#### Changed

- `secantus-pg`: after a clean stop by the same version, an open no longer
  reads every row of the tables with expression indexes.
- `secantusd-pg` exits non-zero when its store does not close cleanly, as
  `secantusd-mdb` already did.
- `secantus-server`: the spill engine opens beside the rest of the start.

#### Fixed

- Stopping a server no longer waits out the sleep of an idle connection, the
  journal flusher, the autovacuum launcher or a periodic job.
- `secantus-pg`: `pg_postmaster_start_time()` and `pg_conf_load_time()` are
  `timestamp with time zone`, so `extract` and `date_trunc` accept them.
