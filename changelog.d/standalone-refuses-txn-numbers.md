### A `--standalone` server refuses a `txnNumber`

Started with `--standalone` (no replica-set advertisement), `secantusd-mdb`
now answers a command that carries a `txnNumber` -- a transaction statement, a
retryable write, `commitTransaction`, `abortTransaction` -- as a standalone
mongod 8.2.11 does: error 20 (IllegalOperation), "Transaction numbers are only
allowed on a replica set member or mongos". It used to run them. `hello`,
`isMaster` and `ping` still answer 50889, and the commands that kill sessions
still run. The default single-node replica-set mode is unchanged.

#### Fixed

- A `--standalone` server accepted transactions and retryable writes that mongod
  refuses. Fixes RM-10003
  (tests/backlog/test_rm_standalone_txn_numbers.py::test_a_standalone_server_refuses_a_txn_number).
