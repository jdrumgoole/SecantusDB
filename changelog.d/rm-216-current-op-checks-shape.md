### `currentOp` lists a running command's interrupt checks and query shape hash

A running command's `currentOp` row now carries `numInterruptChecks`, read
live from the thread running it, and `queryShapeHash`, in the places mongod
8.2.11 puts them.

#### Fixed

- Fixes RM-216, in part (tests/backlog/test_rm_216_current_op_fields.py::test_a_running_commands_row_counts_its_interrupt_checks)
