### mongod's WiredTiger compression options

`secantusd-mdb` takes mongod's own spellings of the three WiredTiger
compression options. A script or service definition written for `mongod`
now starts this server too, and gets the same tables.

#### Added

- `--wiredTigerCollectionBlockCompressor none|snappy|zlib|zstd` makes each
  new collection's table with that compressor, as mongod 8.2.11 does, and
  `getCmdLineOpts` lists it under
  `storage.wiredTiger.collectionConfig.blockCompressor`. Any other value
  stops the server with mongod's message ("Compression option must be one
  of: 'none', 'snappy', 'zlib', or 'zstd'") and its exit code, 1.
- `--wiredTigerJournalCompressor` sets the journal's compressor, taking and
  refusing the same values; snappy stays the default.
- `--wiredTigerIndexPrefixCompression` turns prefix compression off for new
  indexes' tables, with boost's boolean spellings (`on|off`, `yes|no`,
  `1|0`, `true|false`). Anything else is a command-line error with mongod's
  message and exit code 2.

#### Fixed

- `--block-compressor` takes snappy and zstd, which have been built into
  every platform's WiredTiger since mongod's compressors were vendored. It
  refuses lz4 on Windows, where lz4 is not linked. Its help no longer calls
  lz4 the default (snappy is). `none` is now written into the table's
  creation string as `block_compressor=none`, as mongod writes it.

Fixes RM-10014
(`tests/backlog/test_rm_collection_block_compressor.py::test_the_collection_block_compressor_option`,
and its siblings in that file).
