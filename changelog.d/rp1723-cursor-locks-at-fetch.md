### A `FOR UPDATE` cursor locks a row when FETCH reaches it

On the Rust PostgreSQL server, `DECLARE ... FOR UPDATE` (or `FOR SHARE`)
locked every row of its result, and took an xid, before the first FETCH.
PostgreSQL's `ExecLockRows` locks each row as the executor returns it: a
DECLARE locks nothing, and a FETCH or MOVE locks only the rows it reaches.

#### Fixed

- A locking cursor's rows are locked by the FETCH or MOVE that reaches
  them, so another session can still lock a row the cursor has not read.

Fixes RP-1723 (tests/backlog/test_rp_found_rp1418.py::test_a_locking_cursor_locks_a_row_as_it_is_fetched)
