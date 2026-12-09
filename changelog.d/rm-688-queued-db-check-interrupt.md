### A queued dbCheck run counts mongod's interrupt check

The Rust MongoDB server's `currentOp` row of a `dbCheck` run queued behind
another now shows `numInterruptChecks: 1`, as mongod 8.2.11's does: the wait
for its turn checks for an interrupt before it waits and each time it wakes.

#### Fixed

- Fixes RM-688, in part (tests/backlog/test_rm_688_db_check.py::test_a_queued_db_check_counts_one_interrupt_check)
