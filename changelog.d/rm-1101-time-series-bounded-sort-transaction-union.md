### A time-series `$sort` on the time field, a transaction and a `$unionWith` count their interrupt checks

The `numInterruptChecks` of an aggregate over a time-series collection now
matches `mongod` 8.2.11 for a `$sort` on the time field alone (the
`$_internalBoundedSort` stage, ported from `BoundedSorter`), for a statement
inside a transaction, and for a `$unionWith` of one whose `$match` stands
behind a stage of its pipeline.

#### Fixed

- RM-1101: partly fixed
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_time_series_sort_on_the_time_field_counts_its_interrupt_checks`,
  `::test_a_time_series_aggregate_in_a_transaction_counts_its_interrupt_checks`,
  `::test_a_union_of_a_time_series_collection_counts_its_interrupt_checks`).
  The shapes still open decline rather than print another count.

#### Fixed

- A time-series read through the bounded sort reports `hasSortStage` on its line and profile entry, on every batch, as `mongod` 8.2.11 does (RM-363).
- The commit's interrupt-check test holds the journal flusher until the commit is parked in its wait: `mongod` counted 14, not 16, when the flusher finished first under load (`tests/backlog/test_rm_355_364.py::test_a_transactions_commit_counts_its_interrupt_checks`).
