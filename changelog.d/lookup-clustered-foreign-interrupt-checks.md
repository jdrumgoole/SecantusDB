### A `$lookup` over a clustered foreign collection counts its interrupt checks

A `$lookup` on `localField` / `foreignField` whose foreign collection is
clustered by `_id` printed no `numInterruptChecks` on its slow-operation line;
it now counts them as `mongod` 8.2.11 does, as over a plain collection (a
foreign scan, a join on `_id`, an index of the collection's own).

#### Fixed

- Partly fixes RM-1101
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_lookup_over_a_clustered_foreign_collection_counts_its_interrupt_checks`);
  a `$lookup` over a view (`test_a_lookup_over_a_view_counts_its_interrupt_checks`)
  and the shapes the item lists stay open.

#### Changed

- RM-688's batch-time test (`test_extra_index_keys_batches_end_among_identical_keys`)
  repeats a run with a second between two health records on the strength of
  a measurement: `mongod` 8.2.11 under a SIGSTOP duty cycle ended a batch at
  `maxBatchTimeMillis` as this server does (1 of 316 runs, five batches
  where four are written undisturbed). No server change.
- Two test faults CI found on this branch, neither a server fault. The
  kill-loop test judged an error a writer met at the previous cycle's kill
  as a failure before this cycle's (the address in the message was the
  previous server's port, in both occurrences); the item filed for it,
  RM-1093, is closed. `test_a_session_the_catalog_has_seen_reads_no_history`
  holds the journal flusher until the write is parked in its majority wait,
  as the `findAndModify` test does: a Linux `mongod` whose flusher finished
  first made 18 checks, not 19.
