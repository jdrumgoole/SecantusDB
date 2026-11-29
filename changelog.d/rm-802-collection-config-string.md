### A collection's `configString` now builds its WiredTiger table

`create` with `storageEngine: {wiredTiger: {configString: ...}}` makes the
collection's table from that string, laid out as mongod 8.2.11 lays it out:
the string overrides the defaults (block compressor, page sizes) and cannot
change `key_format`, `app_metadata` or logging. A string WiredTiger cannot
parse is refused as mongod refuses it. `value_format` stays `u` (RM-802's
remainder, a decision).

#### Fixed

- The collection's `configString` was checked and stored, but its table was
  made from the defaults, and `==` was accepted. Partly fixes RM-802
  (tests/backlog/test_rm_collection_config_string.py::test_a_collection_table_is_made_from_its_config_string)
