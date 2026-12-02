### Rust PG server: DDL in a transaction block no longer slows as the schema grows

Before this fix, a `CREATE TABLE` inside a transaction block got slower the more tables the database held; in autocommit it did not. This is how migration tools such as Alembic and Django run their DDL. Once a block had written the catalog, each later statement decoded every table definition and every table's index list again through the block's own transaction. In a debug build that was 41 ms a statement with no other table and 142 ms with 400. Now a block reads what it has not written from the shared caches and reads only its own changes through its transaction, as PostgreSQL's relation cache serves any relation the transaction has not invalidated. The same statements now take 33 ms and 36 ms.

#### Fixed

- **Table definitions in a block are no longer decoded from the whole catalog.** A block that has written the catalog takes the committed definitions from the shared cache and lays its own uncommitted ones (or its DROPs) over them. Every catalog write a block makes is noted in that overlay. The shared cache may now also be filled or patched while a block is open: its reads run outside the transaction, and its key log counts a change only once committed.
- **A block's view of a type catalog is no longer rebuilt on every read.** Once a block has noted a row of its own, its view of each type catalog is now memoised against the committed rows and its own rows. A collection where the block has noted no rows is served as committed.
- **Index lists, descriptions and options of tables a block has not touched come from the storage's shared caches.** This applies to the index list, the index descriptions, the registry options and the index-name map, as long as no other session has finished or started a planner write since the block's snapshot. A table whose index catalog or registry row the block wrote is still read through the block's own transaction, and nothing the block reads fills a shared cache. This change is in `secantus-storage`, which the MongoDB server links too; there it takes effect only inside a transaction that has written the index catalog or the collection registry.

Fixes RP-1765 (`tests/backlog/test_rp_catalog_latency.py::test_a_create_table_in_a_block_costs_the_same_at_400_tables`). The new `tests/test_rust_pg_block_ddl_catalog.py` checks a block against PostgreSQL 15.20's answers, step by step:
- unique enforcement through a committed table's index and through the block's own;
- an index another session commits while the block is open;
- the other session's view of the block's tables;
- the rollback.
