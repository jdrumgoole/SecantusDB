### Rust PostgreSQL server: every transaction ends once in the statistics

PostgreSQL counts each transaction as it commits or aborts, keeps the rows
it wrote, and drops what its reads of the statistics saw. This server did
so only at a `COMMIT` / `ROLLBACK` and at the end of a message cycle, and
the second only for a statement that found no transaction open. The
transaction a simple query of several statements, a `DO` or a `CALL` runs
in never ended, nor did that of any simple-query `SELECT` or row write once
the database had a function. Its commit and its rows were missing from
`pg_stat_database` and `pg_stat_user_tables` (the row counts autovacuum
reads), and the session kept reading the statistics it had read first.

#### Fixed

- A statistics snapshot ends with its transaction in a session whose
  database has a function.
- A multi-statement query, a `DO`, a `CALL` and a statement in a database
  with a function count their commits, rollbacks and rows. A `COMMIT` or
  `ROLLBACK` in a `DO` block or procedure counts the transaction it ends.
- A `COMMIT` or `ROLLBACK` outside a block, or in the same pipeline as its
  `BEGIN`, is counted once, not twice. A pipeline that fails at Describe
  counts as a rollback, its rows as dead. An empty query, a Parse on its
  own, an error at Parse, a syntax error in a multi-statement query and a
  fastpath function call are counted.
- A `COPY FROM STDIN` counts its rows, and one that is refused counts as a
  rollback.

Fixes RP-1318 (tests/backlog/test_rp_catalog_reads.py::test_a_stats_snapshot_ends_with_its_transaction_after_create_function).
Fixes RP-1515 (tests/backlog/test_rp_transaction_stats.py::test_a_batchs_transaction_is_counted).
Fixes RP-1516 (tests/backlog/test_rp_transaction_stats.py::test_a_transaction_is_counted_once).
Fixes RP-1517 (tests/backlog/test_rp_transaction_stats.py::test_a_copys_rows_are_counted).
