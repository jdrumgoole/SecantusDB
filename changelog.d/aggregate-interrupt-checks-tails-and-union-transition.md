### `numInterruptChecks` for a stage after a sub-pipeline's blocking stage, a union's opening call and a slot-based `$lookup` with a `$group` or a `$sort` after it

The interrupt checks an aggregate prints fall where `mongod` 8.2.11 makes them
for a `$match` or an `$unwind` after the `$sort` or `$group` of a
sub-pipeline, for the call that opens a `$unionWith`, and for a `$lookup` the
slot-based engine runs with a `$group`, or a `$project` and a `$sort`, after it.

#### Fixed

- A `$match` or an `$unwind` (and a `$skip` or `$limit`) after the blocking
  stage of a `$documents` union's or a `$lookup`'s sub-pipeline printed no
  count; the stages from the last blocking one are now pulled as `mongod`
  pulls them, a tick of the checker for each `getNext`, so each pull of the
  cursor owes the calls its stages make.
- The call that opens a `$unionWith` asks the stages ahead of it, down to the
  cursor stage, for their ends; that tick fell at the pipeline's end, so the
  outer checker's 128th and 256th ticks landed a document late and a check
  fell in the next batch at batches of 2, 5 and 10 over a 300-document union
  (and the `$limit` read in batches of 7 behind a union).
- A `$lookup` the slot-based engine runs whole with a `$group` on top of it
  (the engine takes the group; a batch of groups that fills exactly leaves the
  cursor open), and one with a `$project` and a `$sort` after it, printed no
  count.
- Fixes part of RM-1101 (`tests/backlog/test_rm_1101_aggregate_checks.py::
  test_a_stage_after_a_blocking_one_in_a_documents_union_counts_its_interrupt_checks`,
  `test_a_union_ends_the_stages_ahead_of_it_when_the_cursor_reaches_it`,
  `test_a_group_or_a_sort_behind_a_lookup_the_slot_based_engine_runs_counts_its_interrupt_checks`).
  A `$unionWith` of a time-series collection, and an aggregate over one, still
  print no count (RM-1101).
