### Storage: five fixes to what a crash leaves

#### Fixed

- A standalone store with unlogged data tables (`replica_set(None)` on the
  embedded server, or `--data-nonlogged` without `--replSet`), killed while
  one document was being changed, could abort the process as it opened:
  recovery replayed an older write over a newer one the checkpoint held.
- `updateMany` without `upsert` on a collection dropped at that moment
  answered `WiredTiger error: Invalid argument`; it now matches nothing, and
  no longer makes the collection.
- An aborted or interrupted index build left its entries in the collection's
  `indexSizes`.
