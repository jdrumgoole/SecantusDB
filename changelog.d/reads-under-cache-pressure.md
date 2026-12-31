### Reads no longer wait for another session's large transaction

While an open transaction held more than 20% of the cache, every read on the
MongoDB server waited, even `listCollections`: about 89 seconds, until
WiredTiger rolled that transaction back. `mongod` answers them at once.

#### Fixed

- A read outside a transaction no longer waits for content other sessions have
  yet to write out. WiredTiger is patched for it
  (`cmake/patch_wt_read_cache_wait.py`), so both Rust servers have the fix.
  A read still waits when the cache is full, and writes wait as before
  (`tests/mongod_live/test_reads_under_cache_pressure.py`,
  `crates/secantus-wt/tests/cache_wait.rs`).
- A write that had to wait and ran out of `maxTimeMS` answers as `mongod`'s
  does: a single insert or update that gets its turn finishes, and an update
  of many documents or an `$out` stops, with the `$out` target left as it was.
- An interrupted `$merge` names the aggregate once in its error message.
