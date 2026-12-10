### The first retryable write of a session reads its history as mongod does

A retryable write by a session the server has not seen now makes the two
reads of `config.transactions` mongod makes (`TransactionParticipant::
refreshFromStorageIfNeeded`), with the nested `find` by `parentLsid` logged as
its own `Slow query` line and its locks, execution ticket, admissions and
interrupt checks counted in the write's line.

#### Added

- A `find` takes `{$hint: "<index name>"}` as a hint, as mongod does.

#### Fixed

- A projection of `{_id: 1}` alone enters a query's plan cache shape hash, as
  on mongod. Fixes RM-355 in part
  (`tests/backlog/test_rm_355_364.py::test_the_first_retryable_write_of_a_session_reads_its_history`).
