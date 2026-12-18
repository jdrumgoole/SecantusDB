### The PostgreSQL slice suites run on Windows every week

#### Changed

- The weekly Windows psycopg workflow (`psycopg-windows.yml`) now also runs
  the PostgreSQL slice suites: CI's `pg-oracle` server shard, the same file
  list. It runs against the debug `secantusd-pg.exe` the gauge uses. Until
  now they ran on Linux only. Their first run on Windows (2026-12-18) found
  five faults that show only there (RP-2118..RP-2122). The storage wheel
  that workflow already builds supplies the Python `secantus` package, which
  one test reads a store back through, and `secantusd-mdb`, which the
  cross-protocol hand-offs need. It stays weekly and on demand: no PR builds
  Windows (Joe, 2026-11-25).
- The step clears the `PG*` variables the Windows runner image sets for its
  own PostgreSQL (`PGPASSWORD` among them). libpq offered them to every
  server the tests start, and six login tests then saw a wrong password
  where they had sent none. It also installs the pinned `sqlglot` the
  Python `secantus` package imports.
- The slice tests' `_mongo_server` stops `secantusd-mdb` with CTRL_BREAK
  on Windows, as `_Server` stops `secantusd-pg`. `terminate()` there is
  `TerminateProcess`, a kill. The kill showed a real fault, filed as
  RP-2125 with a gap test that kills the server on purpose: a row
  `secantusd-mdb` wrote just before a crash comes back with the tuple header
  it had lost.
