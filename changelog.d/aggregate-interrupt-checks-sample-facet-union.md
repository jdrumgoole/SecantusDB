### `$sample`, `$facet` and `$unionWith` count their interrupt checks as mongod does

The Rust MongoDB server printed no `numInterruptChecks` on the log line and
profile entry of an `aggregate` with a `$sample`, a `$facet` or a
`$unionWith` stage; mongod 8.2.11 prints one. The counts are now made where
mongod's source makes them. A `$sample` is read through the record store's
random cursor (no planner, one buffer) when the collection holds more than
100 records and the sample is at most 5% of them
(`internalQueryCutoffForSampleFromRandomCursor`), and otherwise through a
top-k sorter that ticks twice a document. A `$facet` ticks the one interrupt
checker its pipelines share, through a tee buffer that asks its source once
more when every consumer has had the documents. A `$unionWith` reads its
collection through a cursor stage and a checker of its own, locking and
planning it when the cursor reaches it, and its `getMore`s count too.
`$lookup` stays open: mongod runs it in the slot-based engine, whose stage
tree this server does not port.

#### Fixed

- `numInterruptChecks` on a `$sample`, a `$facet` over stages that pass one
  document on for each, and a plain `$unionWith`, over twelve to 700
  documents, first batch and `getMore`s. Part of RM-1101, which stays open for `$lookup`
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_sample_a_facet_and_a_union_count_their_interrupt_checks).
