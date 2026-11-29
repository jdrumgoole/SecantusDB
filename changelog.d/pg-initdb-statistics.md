### Rust PG server: a new store starts from the statistics `initdb` leaves

`initdb` writes a statistics file as its single-user backend exits, so a
fresh PostgreSQL 15 cluster's first start already reads counts no session of
its own made: the scans, tuples and blocks of `initdb`'s work, and the VACUUM
FREEZE and ANALYZE it ends with. `secantusd-pg` started a new store from
nothing, so `pg_stat_get_numscans('pg_subscription'::regclass)` read 0 where
PostgreSQL reads 2, and no catalog had a `last_vacuum`.

#### Fixed

- A new store's first start seeds its cumulative statistics from
  PostgreSQL 15.20's own `initdb` file (`pg15_initdb_stats.txt`, dumped by
  `tools/probes/pg15_initdb_stats_dump.py` from a private cluster read with
  `track_counts = off`): 270 relations, under database 0 for a shared
  catalog and database 1 for `template1`'s own, and the two databases'
  entries. `initdb`'s vacuum and analyze times are the store's creation.
  The seed is read once, as PostgreSQL reads and removes the file at its
  first start: a crash before the first clean shutdown still starts from
  nothing.
- Fixes RP-1142 (tests/backlog/test_rp_catalog_reads.py::test_a_fresh_stores_statistics_hold_initdbs_scans)
