### `serverStatus` reports `catalogStats` and `indexStats`

`secantusd-mdb` now reports how many collections, views and indexes of each
kind it holds, and how often each kind of index has been read, as MongoDB does.
The counts are taken from the catalog once and kept until it changes, so
polling `serverStatus` costs the same however many collections there are.

#### Added

- `serverStatus.catalogStats` and `serverStatus.indexStats`.

#### Fixed

- `$indexStats` counts the index a time-series insert uses to look for a stored
  bucket to reopen.
- `$indexStats` starts an index's count again after a `collMod` changes it.
- `listIndexes` on `system.buckets.<name>` shows a 2dsphere index of a
  measurement as MongoDB does: keyed `data.<field>: "2dsphere_bucket"`, with its
  `originalSpec`.
