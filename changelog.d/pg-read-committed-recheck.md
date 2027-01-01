### PostgreSQL server: a statement that waited for a row keeps to the rows it chose

At READ COMMITTED, a statement that waited for another session's row was run
again from the start on a new snapshot. It then also changed, deleted, locked
or counted rows that session had inserted, or changed so that they now
qualified. PostgreSQL rechecks only the row it waited for, in its newest
version, and reads everything else as it was when the statement began.

#### Fixed

- `UPDATE`, `DELETE`, `MERGE`, `SELECT ... FOR UPDATE` / `FOR SHARE`,
  data-modifying `WITH` items, and statements inside functions and `DO` blocks
  now do the same after a wait. A row whose primary key the other session
  changed is followed to its new key.
- **Data loss:** an `INSERT` reported success but its row was missing when a
  trigger function on the table caught an error in an `EXCEPTION` block.
- An `UPDATE` or `DELETE` of a referenced row waits for that row before it
  touches the rows referencing it. It used to hold those while waiting, which
  could end in a deadlock (40P01) where PostgreSQL only waits.
- An `UPDATE` joined to rows a `WITH ... FOR UPDATE` item locks no longer fails
  at commit with 40001 when the lock was lost for a moment.
- A 40001 that a PL/pgSQL function raises itself is answered once. It was taken
  for a write conflict and the statement was run again for ever.
- An error raised in a function called from a correlated subquery keeps its
  DETAIL, HINT and CONTEXT.
