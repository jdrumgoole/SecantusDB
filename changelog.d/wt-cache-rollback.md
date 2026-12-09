### WiredTiger ends an oversized transaction, as on mongod

A multi-document transaction too large for the cache is now rolled back by
WiredTiger itself on the MongoDB server: the oldest transaction is rolled back
once eviction is stuck, as mongod's engine does. The server answers it as
mongod 8.2 does. Until now WiredTiger never got to roll it back here. A
statement's catalog checks ran ahead of the transaction's own session, on a
pooled session with nothing to roll back, and waited in eviction until the
60-second lifetime limit ended the transaction. The dirty budget that stood
in for the rollback is gone from the MongoDB server's store.

#### Fixed

- `secantus-commands` / `secantus-storage`: a transaction's statement runs
  its catalog checks (whether the statement may run in a transaction, views,
  capped collections, the namespace it may create) on the transaction's own
  session once the transaction has begun. mongod likewise runs everything a
  statement reads on the transaction's recovery unit. With a 256 MB cache
  and 1 MB documents, a transaction that waited 60 seconds and then answered
  `InternalError: transaction already closed` is now rolled back at about
  50 MB, in 1.2 s (mongod 8.2.11: 90 MB, 1.1 s).
- `secantus-storage`: WiredTiger rolling a transaction back on its own
  session ends the transaction. A check that had read on regardless can no
  longer run the next statement on a session WiredTiger has told to roll
  back, and that statement gets the rollback's own answer.
- `secantus-wt`: a rollback's reason (`WT_OLDEST_FOR_EVICTION`,
  `WT_WRITE_CONFLICT`, ...) is kept from the failing call, together with the
  session it came from (`take_last_rollback`), as mongod's `wtRCToStatus`
  reads it there. A cursor that failed and was closed on the way out had
  reset the session's own reason, so a cache-pressure rollback answered a
  retryable 112 where mongod answers 388.
- `secantus-commands`: an insert sent as a document sequence reports a
  transaction too large for the cache as the failing document's
  `writeError` 388, as the other insert path and mongod do. It was a
  command error. So does an insert whose catalog read ahead of the batch
  (the collection's validator) meets the rollback, as the batch's first
  document's error: mongod's `performInserts` catches whatever the batch
  throws.
- The RM-1096 and RM-1097 regression tests
  (`tests/backlog/test_rm_1096_1097.py`) now exercise WiredTiger's own
  rollback.

#### Changed

- `secantus-storage`: the transaction dirty budget is
  `StorageOptions::txn_dirty_budget`. It is kept by default and so for the
  PostgreSQL server's store, and turned off by `secantusd-mdb`, the embedded
  `secantus_mdb::Server` and the Python extension (Joe, 2026-12-09). The
  PostgreSQL server links the shared storage and is unchanged.
- `crates/secantus-storage/tests/txn_budget.rs`: with the budget off, an
  oversized transaction is rolled back by WiredTiger, both in a statement
  and in the checks ahead of one.
