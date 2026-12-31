### ALTER TABLE in a REPEATABLE READ transaction no longer damages newer rows

On the PostgreSQL server, `ALTER TABLE ... ADD PRIMARY KEY` inside a
`REPEATABLE READ` or `SERIALIZABLE` transaction left rows other sessions had
committed since the transaction's snapshot without their key: the key column
read as NULL and duplicates of it were accepted. Other statements that rewrite
a table left such rows in the old shape, `TRUNCATE` left them in the table, and
`SET NOT NULL`, `ADD CHECK` and `ADD FOREIGN KEY` did not check them.

New constraints are now checked on every row, with PostgreSQL's errors. A
statement that has to rewrite a row committed since the snapshot fails with
40001 (`could not serialize access due to concurrent update`) and changes
nothing; run the transaction again. PostgreSQL completes such a statement,
because it writes the table to a new file.

#### Fixed

- `secantus-pg`: `ADD PRIMARY KEY`, `SET NOT NULL`, `ADD CHECK` and
  `ADD FOREIGN KEY` check rows committed since the transaction's snapshot.
- `secantus-pg`: `ADD` / `DROP PRIMARY KEY`, `ADD COLUMN` with a value,
  `ALTER COLUMN ... TYPE`, `DROP COLUMN`, `RENAME COLUMN`, `CLUSTER`,
  `TRUNCATE`, and attaching, detaching or dropping a partition are 40001 when
  such a row would be left behind.
