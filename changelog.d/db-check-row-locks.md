### A running dbCheck reports its locks and tickets in currentOp

A `dbCheck` run takes the locks mongod 8.2.11's takes: the global lock in IS,
with a read ticket, for as long as it reads a batch (the throttle's waits
included), and a write's locks for each oplog entry. Its `currentOp` row
reports them, so what a check holds and how long it has held it can be seen
while it runs. Because the locks are real, `fsync: {lock: true}` now holds up
a check's oplog entries; `killOp` and stopping the server end that wait.

#### Fixed

- A run's row has `currentOpTime`, `numYields`, `delinquencyInfo`,
  `numInterruptChecks`, `queues`, `currentQueue`, `locks`, `waitingForLock`,
  `lockStats`, `waitingForFlowControl` and `flowControlStats`. It is `active`
  except while it waits for its turn or the throttle, and `killPending`
  follows `opid`. `numInterruptChecks` is still lower than mongod's.
  Fixes RM-688 in part
  (tests/backlog/test_rm_688_db_check.py::test_a_db_check_row_has_every_field,
  tests/backlog/test_rm_688_db_check.py::test_a_db_check_takes_mongods_locks_and_tickets,
  tests/backlog/test_rm_688_db_check.py::test_a_db_check_row_has_its_held_tickets,
  tests/backlog/test_rm_688_db_check.py::test_a_db_check_waiting_for_a_lock_ends,
  tests/backlog/test_rm_688_db_check.py::test_a_db_check_row_has_the_lock_it_waits_for).
- The `dbCheck` command takes a read's locks, as mongod's does, so it answers
  under `fsync: {lock: true}` and its run waits instead. It took a write's,
  and hung until the unlock. Fixes RM-943
  (tests/backlog/test_rm_688_db_check.py::test_the_db_check_command_takes_a_reads_locks).
- `currentOp`, `killOp`, `setParameter`, `lockInfo`, `logout`,
  `replSetGetConfig`, `replSetFreeze`, `rotateCertificates` and the session
  commands (`endSessions`, `killAllSessions` and the like) take no locks, as on
  mongod, and `replSetGetStatus` and `profile: -1` take a read's. They took a
  write's, so under `fsync: {lock: true}` each hung until the unlock: a driver
  could not close its client, nor could an operation be found or killed. Fixes RM-944
  (tests/backlog/test_rm_688_db_check.py::test_commands_that_write_nothing_answer_under_fsync_lock).
