### A REPEATABLE READ write keeps an index built after its snapshot

A transaction under REPEATABLE READ that had taken its snapshot, then wrote
a row once another session's `CREATE UNIQUE INDEX` had committed, left the
row out of the index, so a second row of the key went in. PostgreSQL reads
its catalog apart from the transaction's snapshot (`CatalogSnapshot`), and
refuses the second row, 23505.

#### Fixed

- A write reads the index catalog it maintains as committed, with the
  transaction's own changes, not through its data snapshot: the plain
  indexes' descriptors and tables in the storage, and the expression
  indexes' key fields in the server. The duplicate check looks at the
  build's committed entries too, as `_bt_check_unique` reads the heap with
  a dirty snapshot, so a row with the key of an older row is 23505.
  The storage change is in `secantus-storage`, which the MongoDB server
  links; it applies to PostgreSQL stores only. Fixes RP-1775
  (`tests/backlog/test_rp_found_rp860.py::test_a_repeatable_read_write_keys_an_index_made_after_its_snapshot`,
  `::test_a_repeatable_read_write_after_an_index`).
- A DELETE or UPDATE under REPEATABLE READ of a row such an index had keyed
  left the old key behind (a later row of that key was refused, and an
  updated row's new key was let in twice). It is now a serialization
  failure (40001) that changes nothing: the build's entry it must remove is
  not in the transaction's snapshot, and WiredTiger refuses the removal as a
  write conflict. PostgreSQL, whose index entries carry no visibility,
  answers these writes without an error.
