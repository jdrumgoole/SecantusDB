### A write's `operationTime` is its own

On a replica-set member, an `insert`, `update`, `delete` or other command
that logged a write now answers the time of its connection's last op as its
`operationTime`, as mongod 8.2's `computeOperationTime` does. It used to
answer the server's clock, which other clients' writes could have moved on
before the reply. A change stream started at that time then missed the write.

#### Fixed

- Fixes RM-969 (tests/backlog/test_rm_040_split.py::test_a_writes_operation_time_is_its_own)
