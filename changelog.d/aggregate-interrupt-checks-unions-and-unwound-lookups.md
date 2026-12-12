### A `$unionWith`, a `$documents` pipeline and an unwinding `$lookup` count their interrupt checks as mongod does

The Rust MongoDB server's `numInterruptChecks` for three more aggregate shapes
now matches mongod 8.2.11. A `$limit` behind a `$unionWith` whose
sub-pipeline unwinds one document into many asks its source one document at
a time, as mongod's `getNext` does, so the unwind's burst is no longer pulled
past the limit. A `$sort`, `$group` or `$count` in a `$documents` union's
pipeline, and one behind a `$lookup` that took the `$unwind` after it in,
count the calls of the stages ahead of them and their own. A `$lookup` that
took an `$unwind` in asks its sub-pipeline for one result at a time, the first
and the one after it (`DocumentSourceLookUp::unwindResult`), so the
sub-pipeline's checks fall in the batch that returns its results.

#### Fixed

- A `$limit` behind a `$unionWith` that unwinds one document counts 4 checks
  in its `getMore`, not 5. Fixes RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_limit_behind_a_union_that_unwinds_one_document_counts_its_interrupt_checks).
- A `$sort` or `$group` in a `$documents` union's pipeline, and behind a
  `$lookup` that took an `$unwind` in, printed no count; a `batchSize` of 5, or
  a 600-document foreign collection under an index, put a check in the wrong
  batch (RM-1101;
  tests/backlog/test_rm_1101_aggregate_checks.py::test_a_blocking_stage_in_a_documents_union_counts_its_interrupt_checks,
  ::test_a_blocking_stage_behind_a_lookup_that_took_an_unwind_in_counts_its_interrupt_checks,
  ::test_a_lookup_that_took_an_unwind_in_asks_its_sub_pipeline_a_result_at_a_time).
- The calls a `$match`, `$redact` or `$unwind` owes for the documents it drops
  after the last it passes on were counted with the first document of the
  batch; they now wait for the end.
