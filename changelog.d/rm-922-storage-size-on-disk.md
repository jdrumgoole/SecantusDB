### Rust MongoDB server: storage sizes are the tables' bytes on disk

`collStats`, `$collStats`, `dbStats` and `listDatabases` answer
`storageSize`, `freeStorageSize`, the index sizes and `sizeOnDisk` from each
WiredTiger table's file size and its bytes available for reuse, as mongod
reads them, in place of the documents' size and an estimate of the entries.

#### Fixed

- Fixes RM-922 (tests/backlog/test_rm_040_split.py::test_sizes_are_the_tables_bytes_on_disk)
