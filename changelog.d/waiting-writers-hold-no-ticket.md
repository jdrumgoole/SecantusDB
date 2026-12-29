### A transaction no longer stalls behind the writers waiting for it

On the Rust MongoDB server, a write that needs a document an open transaction
has changed waits for that transaction to end. While it waited it kept its
place among the operations allowed to run at once. When enough writers were
waiting, no place was left for the transaction itself: its next statement or
its commit stood still until the transaction's 60-second lifetime ran out, and
could then fail with "transaction already closed". Machines with few cores
reached this soonest. A waiting write now gives its place up, as in mongod,
and the transaction goes straight through.

#### Fixed

- A write waiting on a conflict lets its execution ticket and locks go while
  it sleeps, with mongod's pauses between tries
  (tests/mongod_live/test_writers_waiting_on_a_transaction.py).
- `commitTransaction` and `abortTransaction` never wait for a ticket.
- `killOp` ends a write that is waiting on a conflict; it used to be ignored
  until the wait was over.
- A statement running when its transaction's lifetime runs out ends with 290,
  `TransactionExceededLifetimeLimitSeconds`.
- A transaction's lifetime runs from its start. Every statement used to begin
  it again, so a busy transaction never expired. A change to
  `transactionLifetimeLimitSeconds` reaches the job that ends expired
  transactions at once.
- A `findAndModify` that failed on a conflict no longer reports `keysInserted`
  and `keysDeleted`.

#### Added

- `writeConflicts`, in `Slow query` lines, profiler entries, `currentOp` and
  `serverStatus.metrics.operation`.
- `currentOp` lists the statement of an `update`, `delete` or `bulkWrite` with
  its command's `comment`.
