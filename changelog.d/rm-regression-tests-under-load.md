### The oversized-transaction regression test no longer depends on a race mongod itself loses

`test_an_oversized_transaction_is_a_write_error` (RM-1096) came back
`REGRESSED` from the full backlog verify under load and passed when run again.
It is the reference server's own answer that varies, not this one's.

#### Fixed

- Which answer a transaction WiredTiger rolls back under cache pressure gets,
  `TransactionTooLargeForCache` (388) or a retryable `WriteConflict` (112),
  is decided by the share of the cache's dirty leaf bytes the transaction
  holds at that moment, against `transactionTooLargeForCacheThreshold`
  (0.75). Under CPU load mongod 8.2.11 answered 112 in 6 of about 2,100
  oversized transactions and this server in 2, one of them measured at
  19.9 MB of transaction in 27.5 MB of dirty leaf bytes (0.725). The test
  compares the reply's shape with the threshold at 0, where every such
  rollback is the too-large one; the threshold's own answers stay pinned by
  the RM-1097 tests and the storage crate's unit tests. In 3,600 runs under
  the same load no run answered otherwise on either server.
  (`tests/backlog/test_rm_1096_1097.py::test_an_oversized_transaction_is_a_write_error`)
