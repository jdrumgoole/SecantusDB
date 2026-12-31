### ALTER TABLE in a REPEATABLE READ transaction rewrites every row, as PostgreSQL does

On the PostgreSQL server, `ALTER TABLE`, `CLUSTER` and `TRUNCATE` inside a
`REPEATABLE READ` or `SERIALIZABLE` transaction could not rewrite rows other
sessions had committed since the transaction's snapshot, and failed with 40001.
They now write the table to a new file and swap it in when the transaction
commits, so they succeed as they do in PostgreSQL. A rollback, a rollback to a
savepoint or a crash leaves the old file in place.

After an `ALTER TABLE` that PostgreSQL carries out without a rewrite, such as
`ADD PRIMARY KEY` or `DROP COLUMN`, the transaction goes on seeing the rows of
its snapshot. A transaction older than the swap can still read the table; a
write to it is 40001, because it would go to the old file.

#### Fixed

- `secantus-pg`: `ADD` / `DROP PRIMARY KEY`, `ADD COLUMN` with a value,
  `ALTER COLUMN ... TYPE`, `DROP COLUMN`, `RENAME COLUMN`, `CLUSTER`,
  `TRUNCATE`, and attaching, detaching or dropping a partition no longer fail
  with 40001 when another session wrote to the table after the transaction's
  snapshot.
