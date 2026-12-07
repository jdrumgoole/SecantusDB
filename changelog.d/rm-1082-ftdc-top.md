### `top` counts the FTDC collector's reads

The Rust MongoDB server's `top` now lists `local.oplog.rs`,
`config.transactions` and `config.image_collection` from the start, as
mongod 8.2.11 does: its diagnostic collector reads each of them twice a
sample, counted under `readLock` alone and not in `latencyStats`.

#### Fixed

- `top` counts the FTDC collector's reads of the collections it samples.
  Trims RM-1082 (tests/backlog/test_rm_040_split.py::test_top_lists_the_servers_own_reads,
  tests/mongod_live/test_top_ftdc_reads.py::test_ftdc_reads_the_oplog_under_read_lock_alone).
