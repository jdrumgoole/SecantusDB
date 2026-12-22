### PostgreSQL server: a rewrite moves the relation's `relfilenode`

`pg_class.relfilenode` and `pg_relation_filenode()` now move when a statement
rewrites a relation, as PostgreSQL's `RelationSetNewRelfilenode` moves them:
the new filenode is drawn from the oid counter, kept per relation in the
store, written in the open transaction (a rollback puts the old one back) and
kept across a restart.

#### Fixed

- `TRUNCATE`, `VACUUM FULL`, `CLUSTER`, a rewriting `ALTER TABLE` and
  `REFRESH MATERIALIZED VIEW` (not `CONCURRENTLY`) give the relation, its
  TOAST table and the indexes of both new filenodes; `REINDEX` the indexes,
  the TOAST table's included; `ALTER SEQUENCE ... RESTART` and `TRUNCATE ...
  RESTART IDENTITY` the sequence. A `TRUNCATE` of a table this
  subtransaction created or truncated empties it in place and moves nothing
  (`heap_truncate_one_rel`).
- A system catalog moves too: `VACUUM FULL`, `REINDEX TABLE`, `REINDEX INDEX`,
  `REINDEX SYSTEM` and `REINDEX DATABASE` give it (or its indexes and TOAST
  table) new filenodes. A mapped catalog's (`pg_class`, `pg_proc`, ...) is a
  relation-map entry, so its `relfilenode` stays 0 and
  `pg_relation_filenode` answers the moved one; a shared catalog's move is
  seen from every database. `REINDEX INDEX` of a catalog index used to fail
  with 42P01.

Fixes RP-1829 (tests/backlog/test_rp_storage_model.py::test_a_rewrite_moves_the_relfilenode,
tests/backlog/test_rp_storage_model.py::test_each_rewrite_moves_the_files_it_rewrites,
tests/backlog/test_rp_storage_model.py::test_a_catalog_rewrite_moves_its_map_entry)
