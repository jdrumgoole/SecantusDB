### Both Rust servers move to WiredTiger 12.0, the engine mongod 8.2 ships

The MongoDB and PostgreSQL servers now store their data with WiredTiger 12.0,
the version mongod 8.2.11 is built with, in place of 11.2. Our two
group-commit patches, which batch the log syncs of concurrent commits, are
ported to it. Before-and-after throughput was measured on macOS and on Linux
droplets for both servers.

An oversized multi-document transaction is now refused the way mongod refuses
it: a `writeError` 388 on the insert, update or delete that crossed the limit,
where the server answered an `InternalError` carrying a Rust debug dump.
`transactionTooLargeForCacheThreshold` is a server parameter, as on mongod,
and decides whether such a transaction is too large for the cache or a
retryable write conflict.

#### Changed

- `vendor/wiredtiger`: `mongodb-8.2.11` (WiredTiger 12.0) replaces
  `mongodb-7.0.34` (11.2). The `txn_updates` patch is retired; 12.0 counts a
  transaction's updates itself.
- `cmake/patch_wt_dsync_group.py`, `cmake/patch_wt_fsync_group.py`: ported to
  12.0's log code.
- `secantus-wt`: a rollback's reason comes from `WT_SESSION::get_last_error`,
  classified by its sub-level error as mongod 8.2 does.
- `secantus-wt`: a transaction statement's `txnBytesDirty` and
  `txnNumUpdates` are what it added since the last statement. 12.0 no longer
  clears the two on a statistics reset (RM-364, RM-385).
- `secantus-storage`: `compact` and `autoCompact` are WiredTiger 12's own,
  asked with mongod 8.2's configuration strings. The models of WiredTiger
  11.3's background compaction server, `free_space_target` check and dry
  run, built because 11.2 had none, are gone. A dry run now answers
  WiredTiger's estimate. Disabling `autoCompact` interrupts the file in hand.
  The moving average is of bytes rewritten. The `background-compact`
  statistics are WiredTiger's (RM-316, RM-317 retired).
- `secantusd-mdb` opens WiredTiger with mongod 8.2.11's
  `prefetch=(available=true,default=false)` and message configuration.
- `bench/do_pg_bench.py --server-ref`: builds `secantusd-pg` on the droplet
  from a pushed commit, to measure a branch before it is released.

#### Fixed

- `secantus-commands`: an oversized transaction's refusal is the failing
  write's `writeError` 388, unlabelled, and the transaction is then gone
  (`NoSuchTransaction`), as on mongod 8.2.11. Fixes RM-1096
  (`tests/backlog/test_rm_1096_1097.py::test_an_oversized_transaction_is_a_write_error`).
- `secantus-storage`: a transaction rolled back under cache pressure is
  `TransactionTooLargeForCache` only while
  `transactionTooLargeForCacheThreshold` is below 1 and the transaction holds
  more than that share of the cache's dirty bytes; otherwise it is a
  retryable `WriteConflict`, as mongod's `throwAppropriateException` decides.
  The parameter is registered: 0 to 1, default 0.75, settable at startup and
  at runtime. Fixes RM-1097
  (`tests/backlog/test_rm_1096_1097.py::test_the_threshold_is_a_parameter`,
  `::test_threshold_one_makes_it_a_write_conflict`).
