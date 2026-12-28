### A running update or delete names its plan in `currentOp`

On the Rust MongoDB server, a running `update` or `delete` statement is now
listed in `currentOp` and `$currentOp` as `mongod` 8.2.11 lists it: under a
row of its own whose `command` is the statement (`{q, u, multi, upsert}` or
`{q, limit}`), with the plan it runs as `planSummary` (`COLLSCAN`,
`IXSCAN { x: 1 }`), and without `numInterruptChecks` or `queryShapeHash`.

#### Fixed

- A running write's `currentOp` row had no `planSummary`, listed the whole
  command instead of the statement, and carried an interrupt-check count and
  a query shape hash that `mongod` does not print there. Part of RM-216
  (`tests/backlog/test_rm_216_current_op_fields.py::test_a_running_writes_row_names_its_plan`).
