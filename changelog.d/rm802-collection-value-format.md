### A collection's `configString` can set `value_format`, as on mongod

`storageEngine.wiredTiger.configString` with `value_format=S` (or `8t`, `5s`,
`q`, `i`, `x`, any single column WiredTiger accepts) makes the collection's
table as asked and no longer has `value_format=u` forced after it. The
documents are then written as WiredTiger writes that column, as mongod 8.2.11
does: a string keeps what lies before its first NUL, which for a BSON document
is its size header, so `{a: 1}` reads back as `{}`. `validate` reports every
such record invalid (`nInvalidDocuments`, `corruptRecords`, "Detected one or
more invalid documents. See logs."), where it said "Detected N documents that
could not be read." and left `corruptRecords` empty for any unreadable one.

#### Fixed

- A `value_format=S` collection no longer drops the inserting connection: the
  cursor reads and writes a string-valued table as a string.
- Fixes RM-802 (`tests/backlog/test_rm_collection_config_string.py::test_a_collection_config_string_sets_its_value_format`,
  `test_a_string_valued_collection_reads_back_empty_and_validates_invalid`).
  `mongod` reads a second record, an update or a delete of such a collection
  from whatever follows the string in the page and may die on it, which is not
  modelled: a record reads `{}`, so an update or a delete matches nothing and
  an `updateMany` over it fails with "a stored document has no _id". A column
  list of more than one (`SS`) holds no document and the write is refused;
  mongod dies on it.
- Shared storage: `secantus-wt`'s cursor and `secantus-storage`'s collection
  check change, which the PostgreSQL server (`secantusd-pg`) also links. It
  creates no table with a `value_format` but `u`, so it is unaffected.
