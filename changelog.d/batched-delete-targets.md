### A batched delete's targets are server parameters

`deleteMany` removes its documents in batches, and the Rust MongoDB server
now sizes them as mongod 8.2.11 does. `batchedDeletesTargetBatchTimeMS` (5),
`batchedDeletesTargetBatchDocs` (10) and `batchedDeletesTargetStagedDocBytes`
(2097152) can be read with `getParameter`, changed with `setParameter` and
given at startup with `--setParameter`, with mongod's bounds and messages.
0 turns a limit off.

#### Fixed

- The three targets were constants, and both commands refused their names.
  Each delete now reads them once, as it starts.
- The staged-bytes target counts what a staged document holds in memory, 136
  bytes more than its BSON, as mongod does. It counted only the BSON.
- A batch ends where mongod's does: at a target, or before its `applyOps`
  entry would pass mongod's 16 MiB estimate. This server's own limits of
  1000 documents and 4 MiB no longer apply to batched deletes.
- Each batch committed is its own oplog entry. A batch cut short by its time
  target was logged together with the rest of the documents staged with it.
- The regression test for RM-224 turns the time target off on both servers,
  so a loaded machine can no longer split its batches.

Fixes RM-896 (tests/backlog/test_rm_found_rm740.py::test_the_batched_delete_time_budget_is_a_server_parameter,
::test_the_batched_delete_targets_take_mongods_values,
::test_the_batched_delete_targets_end_its_batches,
::test_a_batched_delete_ends_a_batch_before_its_entry_is_too_big,
::test_a_batched_delete_without_targets_is_one_batch).
Fixes RM-848 (tests/backlog/test_rm_found_2026_11_28_batched_delete_params.py::test_a_batched_delete_commits_batches_of_its_target_size,
tests/backlog/test_rm_found_rm740.py::test_a_batch_its_time_target_cuts_is_its_own_entry).
