### `dbCheck`'s `extraIndexKeysCheck` reads the index itself, throttled as mongod's is

The Rust MongoDB server made the keys it checked from the collection's
documents, all at once, so it could never find an extra key. It now reads the
index's own keys, looks up each one's document, and then hashes the batch on a
new snapshot, as mongod 8.2.11 does. Both reads are held to
`maxDbCheckMBperSec` (1 MB a second by default), so a large index takes longer
to check than it did.

#### Added

- A key whose document is gone, or no longer gives that key, is an error in
  the health log, as on mongod, unless `skipLookupForExtraKeys` is set.
- The server parameters `dbCheckMaxTotalIndexKeysPerSnapshot` and
  `dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot`, with mongod's default
  of 1000. They bound each snapshot, and how many identical keys a full batch
  checks before it skips the rest.

#### Fixed

- `maxBatchTimeMillis` ends a batch of keys, and each batch sees the writes
  made before it is hashed.
- The record of a check abandoned in a batch gives its index and its first and
  last keys.
- A check of a clustered collection's `_id` index is skipped with mongod's
  warning: there is no such index.

Fixes RM-688 in part (tests/backlog/test_rm_688_db_check.py::test_an_extra_index_keys_check_is_throttled, tests/backlog/test_rm_688_db_check.py::test_an_extra_index_keys_batch_ends_where_the_throttle_ends_it, tests/backlog/test_rm_688_db_check.py::test_extra_index_keys_batches_end_among_identical_keys, tests/backlog/test_rm_688_db_check.py::test_an_extra_index_keys_check_sees_writes_made_under_it, tests/backlog/test_rm_688_db_check.py::test_an_index_dropped_under_an_extra_index_keys_check, tests/backlog/test_rm_688_db_check.py::test_an_extra_index_keys_check_of_a_clustered_collection, tests/backlog/test_rm_688_db_check.py::test_extra_index_keys_are_recorded_as_mongod)
