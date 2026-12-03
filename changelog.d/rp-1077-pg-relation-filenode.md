### `pg_relation_filenode` answers on the Rust PostgreSQL server

The Rust PostgreSQL server now answers `pg_relation_filenode(regclass)`
instead of refusing it with "not supported yet". It works as PostgreSQL's
`dbsize.c` does. A relation whose kind has storage (a table, an index, a
sequence, a TOAST table or a materialized view) answers its
`pg_class.relfilenode`. A mapped catalog, whose `relfilenode` is 0, answers
the relation mapper's filenode (`pg_class` is 1259). A view, a partitioned
table or an oid `pg_class` does not hold answers NULL. The value is an `oid`,
read through the open transaction, so a relation created in the open block
has one.

#### Fixed

- `secantus-pg` / `secantus-pgplan`: `pg_relation_filenode` is routed beside
  `pg_relation_filepath` and reads the relation's `pg_class` row; the two
  functions share one reading of the `regclass` argument.
  Fixes RP-1077 (tests/backlog/test_rp_storage_model.py::test_relation_filenode)

#### Known gaps

- A relation's `relfilenode` never moves here: PostgreSQL gives a relation a
  new one on `TRUNCATE`, `VACUUM FULL`, `CLUSTER`, `REINDEX` and a rewriting
  `ALTER COLUMN ... TYPE`, and moves a mapped catalog's map entry on
  `VACUUM FULL`. Filed as RP-1829
  (tests/backlog/test_rp_storage_model.py::test_a_rewrite_moves_the_relfilenode).
