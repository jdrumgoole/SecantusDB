### A sequence hands out each value once

`secantusd-pg` could give two sessions the same `serial` value: `nextval` read
the sequence's row, worked out the next value and wrote it, with nothing to
stop another session doing the same between the read and the write. The second
INSERT then failed on the primary key, or, without one, stored a duplicate.
`nextval` after a `setval` in the same transaction block was also undone by a
ROLLBACK, so its values came round again.

Sequences now work as PostgreSQL's `sequence.c` does. The row is locked from
its read to its write. Every sequence function takes `RowExclusiveLock` on the
sequence to the end of its transaction, and `ALTER SEQUENCE`, `DROP` and
`TRUNCATE ... RESTART IDENTITY` take the stronger locks that wait for it, so a
RESTART is no longer written over by a `nextval` beside it. A restart gives the
sequence a new storage relation that commits or rolls back with its
transaction, and with it the values other sessions have cached.

#### Fixed

- Concurrent `nextval`, `serial` and identity inserts never repeat a value
  (`crates/secantus-pg/tests/sequences.rs`), and no longer fail with 40001.
- `setval` is never undone by a rollback, nor are the `nextval`s after it.
- Two sessions altering one sequence both take effect, one after the other;
  the second failed with an internal error.
- `ALTER SEQUENCE` and `TRUNCATE ... RESTART IDENTITY` work in a REPEATABLE
  READ block after another session has drawn from the sequence.
- `setval(s, n, false)` leaves `currval` as it was, `lastval()` follows
  `nextval` alone, and both follow a renamed sequence.
- `ALTER TABLE ... RENAME TO` on a sequence renames it.
- `pg_locks` shows locks on sequences.
- A lock on a table or sequence no longer holds up a session using one of the
  same name in another database.
