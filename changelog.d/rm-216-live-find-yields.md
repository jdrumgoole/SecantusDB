### A running `find` counts its yields as it reads

mongod's plan executor asks its yield policy before every work, so the
`currentOp` row of a long `find` shows `numYields` rising as it reads.
`secantusd-mdb` counted a batch's works once the batch was read, so a
`find` over slow documents listed `numYields: 0` until it ended. Its
classic executor now pings before each work, as mongod's does; the
operation's total is unchanged.

#### Fixed

- A running `find`'s `numYields` in `currentOp` (part of RM-216,
  `tests/backlog/test_rm_216_current_op_fields.py::test_a_running_finds_row_counts_its_yields_as_it_goes`).
