### `$listCatalog` reads the store's catalog, and `collMod` changes a clustered collection's TTL

The Rust MongoDB server's `$listCatalog` now lists the rows of its
`_mdb_catalog`, as `mongod` does, in place of entries built from its
registry. `collMod {expireAfterSeconds}` on a clustered collection answered
`ok` and changed nothing, so documents went on expiring after `"off"`.

#### Fixed

- `$listCatalog` has each index's `multikeyPaths`; a geo index once multikey
  stays so; idents, `local.oplog.rs`'s among them, are named without
  `table:`; collections come in creation order, and views in theirs.
  Fixes RM-928 (`tests/backlog/test_rm_040_split.py::test_list_catalog_multikey`,
  `test_list_catalog_idents`, `test_list_catalog_order`).
- `collMod` sets, changes and turns off (`"off"`) a clustered collection's
  TTL, and refuses any other string. Its oplog entry's
  `collectionOptions_old` leaves out options that are off.
  Fixes RM-1060 (`tests/backlog/test_rm_040_split.py::test_coll_mod_sets_a_clustered_collections_ttl`,
  `test_a_clustered_ttl_turned_off_expires_nothing`).
- `_mdb_catalog` rows hold a collection's options as `mongod` keeps them (its
  order, none at its default), the `_id` index's collation, and their fields
  in `mongod`'s order; `listCollections` lists options in the same order. An
  existing store's rows are rewritten when it is opened.
  Fixes RM-1061 (`tests/backlog/test_rm_040_split.py::test_catalog_rows_are_mongods`).
  Files RM-1063: a `v: 1` index is stored as version 2.
