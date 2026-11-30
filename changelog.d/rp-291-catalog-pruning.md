### A dropped object's catalog space is used again on the Rust PostgreSQL server

PostgreSQL removes the catalog rows a `DROP` left dead when a later read
meets their page, and puts new rows in the space. The Rust PostgreSQL
server's model of its catalogs' heap pages only marked those rows dead, so
every round of DDL in a database made `pg_class` and `pg_type` longer: after
twenty rounds a sequential scan counted 16 and 18 blocks in the statistics
views, where PostgreSQL 15.20 counts 14 and 15, as after one round.

A dropped row is now marked with the transaction that dropped it, and the
reads that PostgreSQL's WAL shows pruning a catalog page prune it here too,
by the page model the server's own tables use. Writing or deleting one of
these catalog rows also gives the transaction its xid, as in PostgreSQL:
`pg_current_xact_id_if_assigned()` was null after `CREATE TABLE`, `CREATE
VIEW` and `DROP`.

#### Fixed

- `secantus-pg`: on-access pruning of the modelled catalog heaps, held back
  by a deleter still running or a snapshot older than it. Fixes part of
  RP-291
  (tests/backlog/test_rp_catalog_reads.py::test_a_dead_rows_space_takes_new_rows);
  the item stays open for other DDL's rows, VACUUM and restarts.
- `secantus-pg`: a transaction that makes or drops a table, a view, a
  function or a database takes an xid. Fixes part of RP-1418
  (tests/backlog/test_rp_found_rp1230.py::test_ddl_that_writes_a_placed_catalog_row_takes_an_xid).
