### Storage: an unclean open no longer reads the whole store, and recovery fixes

A store opened on files of the caller's own (`StorageOptions::files`, as the
agent cloud's workers do) keeps each collection's sizes with the transactions
that move them, so that opening one after a crash, or a branch taken while the
database was in use, no longer counts every document and index entry again.

#### Added

- `StorageOptions::files` stores keep a `secantus_kept_sizes` table and the
  oplog's size through a position; both are gone once the store is opened
  without `files`.

#### Fixed

- A standalone store with unlogged data tables (`replica_set(None)` on the
  embedded server, or `--data-nonlogged` without `--replSet`), killed while
  one document was being changed, could abort the process as it opened:
  recovery replayed an older write over a newer one the checkpoint held. It
  now goes back to the position that checkpoint recorded first, as `mongod`
  recovers to its stable timestamp.
- `updateMany` without `upsert` on a collection dropped at that moment
  answered `WiredTiger error: Invalid argument`; it now matches nothing, and
  no longer makes the collection.
- An aborted or interrupted index build left its entries in the collection's
  `indexSizes`.
- A client that made and dropped tables faster than checkpoints come kept
  every one of their files open until the next (one a minute); past a few
  hundred, a checkpoint is now taken for them.
- A store killed (or copied while in use) just after a collection or index was
  dropped could refuse to open: the dropped table was gone before the drop was
  part of what recovery goes back to. It now stays until then
  (`a_dropped_table_outlives_the_moment_a_crash_goes_back_to`).
- A store killed while a collection's or an index's table was being made or
  dropped could refuse to open with "No such file or directory"
  (`a_store_whose_log_ends_within_a_table_made_or_dropped_opens`).
