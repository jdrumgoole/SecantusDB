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
