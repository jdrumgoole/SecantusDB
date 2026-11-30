### Rust PostgreSQL server: the transaction trace, and subtransactions with xids of their own

`client_min_messages = debug5` now sends PostgreSQL's transaction trace
(`ShowTransactionState`): a line for each level of the transaction as it
starts, commits, aborts and is cleaned up, with its block state, xid,
subtransaction id, command id and committed children. Behind it is a port
of xact.c's transaction state (`xact.rs`), moved where PostgreSQL moves
it. It matches 15.19 over savepoints, errors, `AND CHAIN`, two-phase
commit, multi-statement queries, COPY, PL/pgSQL `EXCEPTION` blocks and
both protocols, apart from what RP-1418 to RP-1421 record.

#### Fixed

- At `debug5` no transaction trace was sent.
  Fixes RP-1230 (tests/backlog/test_rp_found_rp1092.py::test_debug5_traces_a_statements_transaction).
- A savepoint or `EXCEPTION` block that writes now has an xid of its own,
  which its rows carry as `xmin`; they had the top-level transaction's.
  Fixes RP-1423 (tests/backlog/test_rp_found_rp1230.py::test_a_subtransactions_rows_carry_its_own_xid).
- `COMMIT AND CHAIN` / `ROLLBACK AND CHAIN` outside a block is refused
  (25P01). It opened a block, so later writes were lost unless the client
  committed it. A plain `COMMIT` or `ROLLBACK` outside a block now sends
  its WARNING.
  Fixes RP-1425 (tests/backlog/test_rp_found_rp1230.py::test_ending_a_transaction_outside_a_block).
- An extended-protocol `select 1/0` in a block answers 22012. Parse
  aborted the block without reporting the error, and the client was told
  25P02.
  Fixes RP-1426 (tests/backlog/test_rp_found_rp1230.py::test_a_constant_that_fails_to_fold_reports_its_own_error_in_a_block).
- `cmin` no longer counts statements that write nothing (EXPLAIN, VALUES,
  an aggregate, a cursor's statements, PREPARE / EXECUTE, settings, LOCK,
  LISTEN), and now counts a `SELECT ... FOR UPDATE`.
  Fixes RP-1424 (tests/backlog/test_rp_found_rp1230.py::test_only_a_writing_command_takes_a_command_id).
- At `debug2` and below, the extended protocol's Parse and Bind each send
  their DEBUG message.
  Fixes RP-1422 (tests/backlog/test_rp_found_rp1230.py::test_debug2_names_each_parse_and_bind).
