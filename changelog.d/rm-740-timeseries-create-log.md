### A time-series collection's create is logged as mongod logs it

Creating a time-series collection now writes the oplog entries mongod
8.2.11 writes, and replay rebuilds the collection from them.

#### Fixed

- `secantusd-mdb` logged a time-series `create` in its own shape: a
  `create` of the collection itself (with its `timeseries` options and an
  `idIndex`), a buckets `create` with `clusteredIndex` alone, and a
  `createIndexes` of the collection beside the buckets' one. It now logs
  what mongod does: the buckets' `create` with the options mongod keeps for
  them (`clusteredIndex`, `timeseries`, the bucket `validator`), the
  buckets' `createIndexes`, then `system.views`' own `create` and the view
  document's insert, and nothing naming the collection. Replay (crash
  recovery and point-in-time restore) rebuilds the collection's definition
  from the buckets' `create`, and its index from the buckets'. The same
  applies to a time-series `$out` target. `collMod` and `drop` stay open
  under RM-740.
  Fixes RM-740 in part (tests/backlog/test_rm_740_timeseries_ddl_log.py::test_a_time_series_create_is_logged_as_mongods,
  crates/secantus-storage/tests/lifecycle.rs::a_time_series_create_replays_from_mongods_entries).
