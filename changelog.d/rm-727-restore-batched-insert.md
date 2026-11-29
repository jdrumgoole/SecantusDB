### A restore to a batched insert's timestamp applies the whole batch

`secantusd-mdb restore --to-timestamp` at the timestamp of an `insert_many`
(one `applyOps` entry in `local.oplog.rs`) restores every document of the
batch, as mongod applies an entry whole at its one timestamp.

#### Fixed

- The restore once kept only the batch's first document. The storage-model
  work on `rm-batch` already cuts the batch as one; a regression test now pins
  it.

Fixes RM-727 (tests/test_rust_binary_pitr.py::test_rust_binary_restore_to_a_batched_insert_applies_it_whole)
