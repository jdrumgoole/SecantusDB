### The comparisons with mongod that turned `main` red now hold still

Eight runs of `main` in a week failed on a count one or two away from
mongod's, a different test each time. The counts that moved were mongod's
own, for reasons the tests can control. Repeating the repaired tests found
one fault of the server's, in what `currentOp` lists, fixed here too.

#### Fixed

- A running `getMore`'s `currentOp` row keeps the whole of its `cursor` block
  to the end of the operation. Once the last batch had closed the cursor, the
  row listed only its id, without the dates, the counts and the
  `originatingCommand`. The operation now keeps the cursor as the `getMore`
  took it, as mongod's does (`a_get_mores_row_keeps_the_cursor_it_drained`).
- `tests/backlog/conftest.py`: the reference mongods keep dropped tables for
  the length of a run. mongod removes them from a background thread, and a
  read that meets the catalog change counts one or two yields more: 183 of
  974 reads while tables were being removed, none with the removal paused. A
  replicated collection's table goes after five minutes
  (`minSnapshotHistoryWindowInSeconds`), and `system.profile`'s, which every
  comparison drops, at the next checkpoint (`syncdelay`), so both are set.
  Fixes RM-10082 and RM-10081 (`tests/mongod_live/test_yield_iterations.py`).
- `tests/mongod_live/test_yield_iterations.py`: the write tests whose
  subject is a plan's yields acknowledge at `w: 1`. A majority wait that is
  over before it is entered counts up to three interrupt checks fewer.
- `tests/backlog/test_rm_355_364.py`, `test_rm_688_db_check.py`: a read-only
  commit holds the journal flusher as a writing one did, and mongod is
  measured again, five times at most, when its entry was visible before the
  wait for the oplog's holes.
- `tests/mongod_live/test_interrupt_checks.py`: a `$group`'s order is drawn
  on both servers, over the same shuffles of the documents, not on mongod
  alone. Fixes RM-1081 and RM-10035
  (`test_a_pipeline_line_counts_mongods_interrupt_checks`).
- `tests/backlog/test_rm_bucket_catalog.py`: 61 time-series buckets, not 21.
  Buckets expire by stripe, and 21 of them could miss each other in the 32
  stripes, about once in a thousand runs, on mongod too. Fixes RM-1095
  (`test_idle_buckets_expire_past_the_memory_threshold`).
- `tests/backlog/test_rm_216_current_op_fields.py`: a running operation's
  row is looked for while it runs, not once at a fixed time.
- `crates/secantus-storage/tests/txn_budget.rs`: the test of an oversized
  transaction's rollback has a 512 MB cache. In 128 MB, the few 1 MB pages
  eviction was rebuilding, which count twice, could take the transaction's
  share of the dirty bytes under mongod's 0.75 threshold, and the answer was
  then a `WriteConflict`, by the same rule.
