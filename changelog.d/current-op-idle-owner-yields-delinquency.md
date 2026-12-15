### `currentOp` lists idle cursors and sessions to their own users, and a running row counts its yields

With `--auth` on, `$currentOp` without `allUsers` (and `currentOp` with
`$ownOps`) now lists an idle cursor only to the user who opened it, and an
idle session only to the user its `uid` digests, as `mongod` 8.2.11 does;
every caller used to see them all. A running operation's row also lists the
yields it has made as they happen (`numYields` was always 0), and a
`delinquencyInfo` once it held an execution ticket past
`delinquentAcquisitionIntervalMillis`, right after `numYields`. A
transaction at `majority` lists `readTimestamp: Timestamp(0, 0)` as `local`
does, which is what `mongod` reads it at.

#### Fixed

- An idle cursor or idle session is filtered by its user under `--auth`
  (RM-216, `tests/backlog/test_rm_216_current_op_fields.py::test_idle_cursors_and_sessions_are_listed_to_their_own_users`).
- A running row's `numYields` and `delinquencyInfo` are live
  (`test_a_running_writes_row_counts_its_yields_and_delinquency`), and a
  `majority` transaction's `readTimestamp` is `Timestamp(0, 0)`
  (`test_a_majority_transactions_read_timestamp_is_zero`).
