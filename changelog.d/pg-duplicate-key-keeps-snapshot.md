### A duplicate-key error no longer moves a REPEATABLE READ block to a newer snapshot

On the PostgreSQL server, a `REPEATABLE READ` or `SERIALIZABLE` block that
wrote a key another session had committed since its snapshot answered 23505,
as PostgreSQL does, but had moved to a newer snapshot to find it. After
`ROLLBACK TO SAVEPOINT` it read rows it should not have seen. The server now
finds the duplicate, and waits for another session that holds the key, while
the block stays on its own snapshot.

A statement that waited for such a session goes on when that session rolls
back, also when something else was committed meanwhile; that was 40001. A
PL/pgSQL statement waits where it is, so an `EXCEPTION` block no longer
catches a 40001 that PostgreSQL does not raise.

#### Fixed

- `secantus-pg`: after a duplicate-key error and `ROLLBACK TO SAVEPOINT`, a
  `REPEATABLE READ` or `SERIALIZABLE` block goes on reading its own snapshot.
- `secantus-pg`: a statement in such a block that waited for another session's
  row no longer fails with 40001 when that session rolls back.
- `secantus-pg`: an `UPDATE` in such a block that meets both a row changed
  since the snapshot and a duplicate key answers 40001, not 23505.
