### Rust MongoDB server: `currentOp` lists a session idle in a transaction

A session whose multi-document transaction is open but running no statement
is listed by `currentOp` and `$currentOp` as an `idleSession` row, as mongod
8.2.11 lists it: its `lsid`, the locks the transaction holds between
statements, its lock counts and a `transaction` block with its number, start
and expiry. `$currentOp: {idleSessions: false}` leaves the rows out.

#### Fixed

- `currentOp` / `$currentOp` listed no `idleSession` rows.
  Fixes RM-216, part (tests/backlog/test_rm_216_current_op_fields.py::test_an_idle_transactions_session_is_listed)
