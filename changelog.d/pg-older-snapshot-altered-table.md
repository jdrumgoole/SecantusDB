### A REPEATABLE READ transaction reads a table altered since its snapshot as PostgreSQL does

On the PostgreSQL server, a `REPEATABLE READ` or `SERIALIZABLE` transaction
that first used a table after another session had altered it read its
snapshot's rows with the new column list. A renamed column, or the column of a
new primary key, came back as `NULL`, and a table dropped and created again
showed the old one's rows. Such a transaction now sees its snapshot's rows
under the table's latest definition, and no rows of a table that has been
rewritten since, as in PostgreSQL. A write to such a table can fail with
40001, also where PostgreSQL accepts it; run the transaction again.

`DROP TABLE` followed by `ROLLBACK TO SAVEPOINT` in such a transaction brought
the table back with the snapshot's rows only, so its commit lost every row
other sessions had committed since the snapshot. The dropped table itself now
comes back, with all its rows.

#### Fixed

- `secantus-pg`: a renamed column, or the column of an added primary key, no
  longer reads as `NULL` in a transaction whose snapshot is older than the
  change; the same holds in views, functions, partitions and expression
  indexes.
- `secantus-pg`: `DROP TABLE` or `DROP SCHEMA` undone by `ROLLBACK TO
  SAVEPOINT` in a `REPEATABLE READ` transaction no longer loses rows other
  sessions committed after its snapshot.
- `secantus-pg`: `ALTER COLUMN ... TYPE` between `text`, `varchar` and `char`
  counts as a rewrite in the cases PostgreSQL rewrites.
