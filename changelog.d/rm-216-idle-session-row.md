### `currentOp`'s `idleSession` row names its connection and times

A session idle in an open transaction is now listed by `currentOp` and
`$currentOp` with the fields mongod 8.2.11 gives it: the connection that ran
its last statement (`client`, `connectionId`, `appName`, `clientMetadata`)
and, in its `transaction` block, `timeActiveMicros`, `timeInactiveMicros`,
the `readConcern` of its parameters (with its `provenance`) and, at `local`,
`readTimestamp`.

#### Fixed

- Fixes RM-216, in part (tests/backlog/test_rm_216_current_op_fields.py::test_an_idle_sessions_row_has_mongods_fields)
