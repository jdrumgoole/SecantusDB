### `currentOp` rows carry mongod's session, plan and lock detail

The Rust MongoDB server's `currentOp` and `$currentOp` rows now report what
mongod 8.2.11's do for a running command and an idle cursor.

#### Fixed

- A running command's row has `currentOpTime`, `isFromUserConnection`,
  `threaded`, its session's `lsid`, `redacted`, `queryFramework`,
  `planSummary`, `numYields`, and the `locks`, `waitingForLock`,
  `lockStats` and flow control fields of the locks its statements take.
- An idle cursor's row has its `lsid` and `planSummary`, and its `cursor`
  block `createdDate`, `lastAccessDate`, `nDocsReturned`,
  `nBatchesReturned`, `noCursorTimeout` and `originatingCommand`.

Fixes RM-216, in part (tests/backlog/test_rm_216_current_op_fields.py::test_a_running_operations_row_has_mongods_fields, tests/backlog/test_rm_216_current_op_fields.py::test_an_idle_cursors_row_has_mongods_fields); idle sessions and `allUsers` stay open.
