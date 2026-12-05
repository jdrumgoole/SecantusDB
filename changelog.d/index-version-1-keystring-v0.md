### A `v: 1` index is keyed in KeyString V0, as `mongod` keys it

An index created with `v: 1` is now a version 1 index on disk: its table is
keyed in KeyString V0 (`formatVersion` 6, or 13 when unique) and its
`_mdb_catalog` row says `v: 1`, so a `mongod` 8.2.11 handed the store lists
it as version 1 and validates its entries, and `secantusd-mdb` adopts and
serves a version 1 index a `mongod` store holds instead of refusing the store.

#### Fixed

- A `v: 1` index was keyed as a version 2 one and its catalog row said 2;
  `secantus-core`'s KeyString now has version V0 (raw mantissa bytes for a
  fractional double, raw bits for a small or large one, a 2-bit `-0.0`), and
  the storage writes, reads, plans and `dbCheck`s such an index in it.
- A Decimal128 under a `v: 1` index is refused as `mongod` refuses it:
  `UnsupportedFormat` (12) "Index version does not support NumberDecimal",
  a writeError on insert and under the executor wrapper on update.

Fixes RM-1063 (tests/backlog/test_rm_storage_model.py::test_mongod_opens_a_version_1_index_as_one,
tests/backlog/test_rm_storage_model.py::test_a_version_1_index_is_keyed_in_keystring_v0)
