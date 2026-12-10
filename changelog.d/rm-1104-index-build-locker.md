### The index build thread's line follows from the locks it takes

`secantusd-mdb` writes the same `Slow query` line for an index build as mongod 8.2.11 does: the build thread's `locks`, `flowControl`, execution admissions, `numYields` and `numInterruptChecks` now fall out of a model of the lock grants that thread makes, in place of the fixed counts charged per phase before. The `createIndexes` command's own line carries its own `locks`, `flowControl`, admissions and `numInterruptChecks`, no longer the build's.

#### Fixed

- A build's line lists the locks of mongod's build thread (`Global r 2, w 7`, `Collection r 1, w 5, W 2`, `Mutex r 1`, `oplog r 1`), five flow control tickets, seven execution admissions, and a yield every thousand documents with its four grants, a ticket and a `numYields`. The connection's line no longer lists them (`Collection W 1, w 1`). Fixes RM-1104 (`tests/backlog/test_rm_355_364.py::test_an_index_build_counts_its_interrupt_checks`, `::test_create_indexes_counts_its_own_interrupt_checks`).
- A build waits for its last optime before the interceptors to be majority committed only when the journal flusher has not covered it yet, as mongod does, which is why a compound index built 71 checks on mongod and 73 here in one CI run.
