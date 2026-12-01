### `currentOp` lists a running `dbCheck`, and `killOp` ends it

The Rust MongoDB server's background `dbCheck` runs could be neither seen nor
stopped. Each is now an operation of its own, as on mongod 8.2.11.

#### Added

- `$currentOp` with `idleConnections: true`, and `currentOp` with `$all`, list
  each run (`desc: "dbCheck"`, `active: false`) with its parameters, the
  documents checked out of the collection's, and the throttle's rates. A run
  waiting in the queue has no namespace, command or clock yet.
- `killOp` ends a run, throttled or queued. The health log records
  "Interrupted: operation was interrupted", and the oplog has no stop entry.
  Unlike mongod 8.2.11, killing a queued run does not stop the queue.

#### Fixed

- `batchWriteConcern` is reported with mongod's defaults, `w: 1` and
  `wtimeout: 0`, filled in.
- A whole database's check is reported without `secondaryIndexCheckParameters`.

Fixes RM-688 in part (tests/backlog/test_rm_688_db_check.py::test_a_running_db_check_is_listed_by_current_op, tests/backlog/test_rm_688_db_check.py::test_a_db_check_row_has_its_progress, tests/backlog/test_rm_688_db_check.py::test_kill_op_ends_a_db_check, tests/backlog/test_rm_688_db_check.py::test_kill_op_ends_a_queued_db_check)
