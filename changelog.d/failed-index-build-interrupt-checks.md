### A createIndexes that fails on a duplicate key logs its build thread's line

A unique index built over documents that share a key fails at the build's
commit. `mongod` 8.2.11 writes the build thread's `Slow query` line for it, with
the locks, tickets and `numInterruptChecks` of a build that succeeded, and the
command's line with its own `numInterruptChecks` and `errName: DuplicateKey`.
This server wrote neither the build line nor the count. Its build thread now
takes the commit's lock grants and its last check before the duplicate key is
reported, and the command counts the one check its wait on the build makes when
it throws.

#### Fixed

- A `createIndexes` failing with `DuplicateKey` prints the build thread's line
  (73 checks over twelve documents on a replica set) and its command's
  `numInterruptChecks` (27).
- Narrows RM-1104 (`tests/backlog/test_rm_355_364.py::test_a_failed_index_build_counts_its_interrupt_checks`).
