### `dbCheck` abandons the index kinds mongod does not check; `applyOps` parses `createDatabaseMetadata` and `importCollection`

The Rust MongoDB server now answers these as mongod 8.2.11 does instead of
refusing them as unsupported.

#### Fixed

- `dbCheck` with `validateMode: "extraIndexKeysCheck"` on a 2dsphere, 2d or
  wildcard index no longer fails with 115. It writes its start and stop
  entries around a health-log warning, "abandoning dbCheck extra index keys
  check because index type is not supported", as mongod does.
- An `applyOps` `createDatabaseMetadata` entry applies as a no-op (`true` in
  `results`). An `importCollection` entry is parsed as
  `importCollectionOplogEntry`, with mongod's 14 / 40414 / 207 errors for a
  wrong type, a missing field or a bad UUID. A `modifyCollectionShardingIndexCatalog`
  entry is refused with mongod 8.2.11's 2 (not one of its entry commands).

Fixes RM-688 (tests/backlog/test_rm_219_diag_query_settings.py::test_db_check_extra_index_keys_remainder, tests/backlog/test_rm_219_diag_query_settings.py::test_apply_ops_other_entries)
