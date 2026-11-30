### Rust PG server: a row's `xmin`, `cmin`, `xmax` and `ctid` are kept beside its document, store format 14

PostgreSQL keeps these in the tuple's header, beside the row's data.
`secantusd-pg` kept them as `__sys_*` fields of the row's document, so
`mongod` showed four extra fields in every row of a SQL table. They are now
in a private table, `secantus_pg_tuple_headers`, keyed by the collection's
ident and the RecordId and written in the document's own transaction. `mongod`
ignores that table and reads the columns alone.

Both Rust servers link this storage. A store in format 13 is refused by name:
dump it with the build that wrote it and restore it into a new store.

#### Changed

- **Store format 14.**
- A row that `secantusd-mdb` writes loses its tuple header, because it is no
  longer the version the header describes: in SQL its `ctid` and `xmin` are
  NULL until SQL next writes it. A row it leaves alone keeps its own.
  (tests/test_rust_pgserver_slice.py::test_a_row_mongodb_writes_loses_its_tuple_header)

#### Fixed

- `mongod` 8.2 reads a table `secantusd-pg` wrote without `__sys_*` fields.
  Fixes RP-1074 (tests/backlog/test_rp_storage_model.py::test_mongod_reads_a_table_the_sql_server_wrote).
  The oplog's entries still carry them (RP-1522).
  A filtered SQL scan now also reads each row's header (RP-1529).
