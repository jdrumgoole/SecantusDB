### A transaction's commit and an `afterClusterTime` read count their interrupt checks as mongod does

`commitTransaction` now prints mongod 8.2.11's interrupt checks, locks, execution admissions, flow control tickets and write concern, and a `find`, `distinct` or `aggregate` carrying `readConcern.afterClusterTime` takes the oplog-visibility wait's locks.

#### Fixed

- `commitTransaction`'s slow-query line counts 16 checks after writes and 17 after reads (RM-355, `tests/backlog/test_rm_355_364.py::test_a_transactions_commit_counts_its_interrupt_checks`).
- A non-transaction read with `afterClusterTime` counts 7 checks, 3 admissions and the transition lock (RM-355).
