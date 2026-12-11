### A read of a collection that does not exist no longer registers it

Once a `collMod` had moved an index, the planner's read of a collection's
index order minted a UUID for whatever collection it was asked about, and
minting writes the registry row. A `find`, `explain` or `count` of a
collection that did not exist therefore left a registry row with no
documents' table, and the upsert that then created it found the row, took the
collection for existing and failed with `WiredTiger error: WtError { code: 2,
message: "the collection has no table" }`. Reads now ask for a UUID the
collection already has and write nothing.

#### Fixed

- A `find`, an `explain` or a `count` of a missing collection leaves it (and
  `explain.dry.run`) out of `listCollections`, and an upsert that creates it
  afterwards works, on a server where a `collMod` has moved an index.
- Fixes RM-10001
  (`tests/backlog/test_rm_10001_read_registers_collection.py::test_a_read_of_a_missing_collection_does_not_register_it`).
  The change is in `secantus-storage`, which the PostgreSQL server links too;
  no SQL path reads `index_order`.
