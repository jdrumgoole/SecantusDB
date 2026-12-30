### CREATE INDEX in a REPEATABLE READ transaction indexes every row

On the PostgreSQL server, `CREATE INDEX` inside a `REPEATABLE READ` or
`SERIALIZABLE` transaction left out rows other sessions had committed since
the transaction's snapshot. Queries through the index then missed those rows,
and a unique index accepted duplicates of them. The index is now built over
every row the table holds, as PostgreSQL builds it, and a unique one is refused
if two of those rows share a key. `ALTER TABLE ... ADD UNIQUE` is fixed too.

An index built this way by an earlier release still lacks the rows: run
`REINDEX` on it, outside such a transaction.

#### Fixed

- `secantus-storage`: `Storage::latest_rows` gives the rows a table holds when
  a transaction's snapshot is behind them, and an index built in a transaction
  is built over them. That transaction does not read through the index.
- `secantus-pg`: `CREATE INDEX`, `ADD UNIQUE` and `REINDEX` of an index a failed
  `CONCURRENTLY` build left check and key those rows. `ON CONFLICT` with a row
  committed since the snapshot is 40001 under an index the transaction built.
