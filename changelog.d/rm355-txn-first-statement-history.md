### A transaction's first statement logs its session's history read

The first statement of a transaction over a new client's session reads the
session's history from `config.transactions`, as `mongod` 8.2.11's
`TransactionParticipant::refreshFromStorageIfNeeded` does for any command that
checks a session out for the first time. The nested `find` is logged before the
statement's line with the locks of a transaction's operation (the
`MultiDocumentTransactionsBarrier` and transition lock beside each global lock,
database and collection locks for the reads) and mongod's admission counts.

#### Fixed

- A transaction's first statement over a session the server has not seen reads
  and logs the history of `config.transactions` (RM-355,
  `tests/backlog/test_rm_355_364.py::test_a_transactions_first_statement_logs_its_history_read`).
  The execution admissions and interrupt checks of that statement stay open
  in RM-355.
- The `--filePermissions` regression test (RM-690) compares a mode as the
  running kernel leaves it after `chmod`: macOS drops the sticky bit of a
  socket for a non-root caller, so `-1` read as 07777 gave 05777 there, on
  `mongod` as here.
