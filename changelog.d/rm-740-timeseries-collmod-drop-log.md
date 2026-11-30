### A time-series collection's collMod and drop are logged as mongod logs them

Changing or dropping a time-series collection now writes the oplog entries
mongod 8.2.11 writes, and replay rebuilds the change from them.

#### Fixed

- `secantusd-mdb` logged a time-series `collMod` on the collection itself,
  with the definition it stores, and a drop as the buckets' drop, then the
  collection's. It now logs a `collMod` on `system.buckets.<name>`, holding
  what the command gave (`"off"`, only the changed `timeseries` fields) and
  the buckets' options before it, after the replacement of the view
  document when the bucket span changes. A drop is the view document's
  delete, then the buckets' drop, which removes the collection's definition
  in the same transaction. `dropDatabase` no longer logs a drop of a
  time-series collection or a view. Replay (crash recovery and
  point-in-time restore) applies these to the collection, and applies a
  `collMod` that hides an index, prepares it to be unique or makes it
  unique, which it ignored. Replaying a time-series view document no longer
  adds a view's options to the collection. The shared storage crate
  changes; the PostgreSQL server links it.
  Fixes RM-740 (tests/backlog/test_rm_740_timeseries_ddl_log.py::test_a_time_series_collmod_and_drop_are_logged_as_mongods,
  tests/backlog/test_rm_740_timeseries_ddl_log.py::test_time_series_ddl_entries_hold_what_mongods_do,
  crates/secantus-storage/tests/lifecycle.rs::a_time_series_collmod_and_drop_replay_from_mongods_entries).
