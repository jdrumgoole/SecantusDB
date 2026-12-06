### `top` counts a change stream's read of the oplog

The Rust MongoDB server's `top` now counts the read of `local.oplog.rs`
that a change stream's `aggregate` makes, in `commands` and `readLock`,
as mongod 8.2.11 does for a collection, database or cluster stream.

#### Fixed

- A change stream's `aggregate` counts one read of `local.oplog.rs` in
  `top`; its getMores count none. Trims RM-1082
  (tests/mongod_live/test_top_change_stream.py::test_a_change_stream_counts_one_read_of_the_oplog),
  whose gap test now compares against a replica-set mongod, as a standalone
  one has no oplog.
