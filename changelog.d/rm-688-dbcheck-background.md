### `dbCheck` runs in the background, bounded and throttled as mongod's does

The Rust MongoDB server's `dbCheck` now answers at once and does its work on a
background thread, with mongod 8.2.11's options, batches and health log. A
check is held to 1 MB a second by default, as on mongod, so a large collection
takes longer than it did: `maxDbCheckMBperSec` changes that, and 0 lifts it.

#### Added

- The server parameters `maxDbCheckMBperSec`, `dbCheckHealthLogEveryNBatches`
  and `dbCheckMaxRunsOnQueue`, with mongod's defaults and limits.
- Single-collection checks queue, at most five with the running one; one more
  is recorded in the health log as "too many dbcheck runs in queue". Every
  25th batch of a check has a health-log record. A server that stops ends its
  checks before it closes the store.

#### Fixed

- `start`, `end`, `maxSize` and `maxBatchTimeMillis` bound a check. Each batch
  is read on its own snapshot, whose timestamp its oplog entry carries.
- Options of the wrong type or out of range are refused with mongod's errors,
  and so are `maxBytesPerBatch` and `maxCountPerSecond`, which 8.2.11 does not
  have. `local`, unreplicated collections and a missing database are refused.
- A whole database's check splits each collection into batches and gives each
  one's bounds. A check of a dropped collection is abandoned, and says so in
  the health log.

Fixes RM-688 in part (tests/backlog/test_rm_688_db_check.py::test_db_check_options_are_parsed_as_mongod, tests/backlog/test_rm_688_db_check.py::test_db_check_batches_as_mongod, tests/backlog/test_rm_688_db_check.py::test_db_check_collection_kinds_as_mongod, tests/backlog/test_rm_688_db_check.py::test_db_check_runs_in_the_background_as_mongod, tests/backlog/test_rm_688_db_check.py::test_identical_db_check_runs_take_turns, tests/backlog/test_rm_688_db_check.py::test_db_check_parameters_as_mongod)
