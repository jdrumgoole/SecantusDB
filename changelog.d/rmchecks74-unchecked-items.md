### Two backlog items checked against mongod 8.2.11 and closed with tests

The unchecked backlog items were re-probed against `mongod` 8.2.11.

#### Fixed

- RM-133: the full-document oplog entry is already trimmed. An update writes
  a `$v: 2` diff, a replacement the document, and every entry is the size
  `mongod` writes (`tests/mongod_live/test_oplog_size.py`).
- RM-390: a write of many through a plain equality, an equality prefix of a
  compound index, an `$and` or an `$or` over a clustered collection writes
  part-way when out of `maxTimeMS`, as `mongod` does
  (`tests/backlog/test_rm_found_2026_11_10_rm390.py`).
