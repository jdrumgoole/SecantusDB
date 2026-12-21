### `pg_locks` lists predicate locks

A SERIALIZABLE transaction's predicate locks now appear in `pg_locks`, as
PostgreSQL's `GetPredicateLockStatusData` reports them.

#### Fixed

- Each predicate lock is a granted, non-fast-path `SIReadLock` row of
  locktype `relation`, `page` or `tuple`, naming the database by its OID
  and carrying the pid of the transaction holding it, a finished one's
  included until its locks are cleared.

Fixes RP-1504 (tests/backlog/test_rp_287_found.py::test_pg_locks_lists_predicate_locks)
