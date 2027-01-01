### A store keeps what a standalone `mongod` wrote to it

A store that `secantusd-mdb` had closed, that `mongod` then opened without
`--replSet`, lost what `mongod` created there when `secantusd-mdb` opened it
again: new collections were deleted, and new or changed indexes, views and
collection options were ignored. `mongod` then refused to start on the store.

The server told that another one had written the store by its oplog, and a
standalone `mongod` writes none. It now also goes by WiredTiger's log, which
every open of a store moves on. A store that passed only between
`secantusd-mdb` and a `mongod` replica-set member was not affected.

The first start after this upgrade compares the store with MongoDB's catalog
once.

#### Fixed

- Collections, indexes, views and `collMod` changes made by a standalone
  `mongod` are kept and served, whether the store was closed cleanly or the
  server was killed.
- A table named in MongoDB's catalog is never removed at startup.
