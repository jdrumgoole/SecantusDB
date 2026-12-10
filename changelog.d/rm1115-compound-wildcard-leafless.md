### A compound wildcard index keys a document with nothing under its wildcard field

`mongod` 8.2.11 keeps one key (`MinKey` for the path and the value) for a
document that holds one of a compound wildcard index's other fields but nothing
under its wildcard field, and `validate` counts it in `keysPerIndex`; `{}` and a
document with none of the other fields have none. The storage wrote none.

#### Fixed

- `secantusd-mdb` writes and removes that key, so a store it writes holds the
  keys `mongod` would have (RM-1115,
  `tests/backlog/test_rm_plan_enumerator_leftovers.py::test_a_compound_wildcard_index_keys_a_document_with_no_wildcard_leaf`).
- `explain` of a scan of a compound wildcard index examines the multikey
  metadata key that follows the last range of a descending `y`: `{y: {$in:
  [0, 2]}}` over `{y: -1, $**: 1}` examines 102 keys, as `mongod` does (RM-1115,
  `...::test_a_descending_compound_wildcard_index_counts_the_keys_mongod_does`).
  The item stays open for a range over `x` that `mongod` seeks 5 times.
