### A sequence's value is made durable with the transaction that took it

With `synchronous` commits, `secantusd-pg` waited for the disk twice on each
insert into a table with a `serial` key: once for the sequence and once for the
row. The sequence's own commit no longer waits when a transaction is open. That
transaction's commit comes after it in the log and waits for both, as in
PostgreSQL, where `nextval` only writes its record and the commit flushes it. A
transaction that only took a value still waits at its commit.

#### Changed

- `secantus-storage`: `without_commit_sync`, for commits made beside an open
  user transaction; `commit_user_transaction` syncs the log for them
  (`crates/secantus-storage/tests/commit_sync.rs`).
