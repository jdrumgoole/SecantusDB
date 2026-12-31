### PostgreSQL server: `ON CONFLICT DO NOTHING` waits for a change in progress

`INSERT ... ON CONFLICT DO NOTHING` skipped its row as soon as it found the key
taken, also when another open transaction was deleting or updating the row that
held it. When that transaction then deleted the row, neither row was left.
PostgreSQL waits until the other transaction ends, and inserts if the key is
free by then.

#### Fixed

- `INSERT ... ON CONFLICT DO NOTHING` waits for a transaction, prepared ones
  included, that has changed the row holding the key. It does not wait for one
  that has only locked the row, such as `SELECT ... FOR UPDATE`.
- In a `REPEATABLE READ` or `SERIALIZABLE` transaction it answers 40001 when
  that row was changed since the snapshot, as PostgreSQL does. Where the change
  freed the key PostgreSQL inserts the row; this server answers 40001 there too.
- An `INSERT ... SELECT ... ON CONFLICT` that waited goes on reading the rows
  its `SELECT` had seen.
