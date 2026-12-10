### A `findAndModify`'s slow-query line counts its interrupt checks, and a write by `_id` `$in` is read as mongod reads it

The `Slow query` line of a `findAndModify` of an ordinary collection now
carries `numInterruptChecks` as `mongod` 8.2.11 counts it, and the plans of
the writes that count it are `mongod`'s.

#### Fixed

- A `findAndModify` printed no `numInterruptChecks`; it prints mongod's for
  a retryable or plain update, upsert, remove and replace, sorted or not,
  with or without a projection, over a collection that is not there, and
  after a duplicate key or a validator failure. An `_id` read under a
  projection is read by IDHACK under the write and the projection, and a
  collection that is not there is planned as an EOF with no planner check
  of its own. Shapes that count differently (an upsert that creates its
  collection, a query with candidate plans, a view, a capped collection)
  print none, as before. Fixes RM-1103 in part
  (`tests/backlog/test_rm_355_364.py::test_each_find_and_modify_shape_counts_mongods_interrupt_checks`).
- An `update`, `delete` or `findAndModify` whose filter is `{_id: {$in: [v]}}`
  was planned as an `_id` equality (`EXPRESS_UPDATE` / `EXPRESS_DELETE`);
  `mongod` reads it by IDHACK (`UPDATE` / `IDHACK`), in `explain`, the plan
  summary and its checks
  (`tests/backlog/test_rm_355_364.py::test_a_write_by_an_id_in_of_one_value_is_read_by_idhack`).
- A write sorted on an indexed field whose filter is an `_id` equality was
  treated as having candidate plans; mongod makes no planner choice for an
  `_id` point write.
- A collectionless `aggregate` whose `$lookup` or `$unionWith` reads a
  collection held its command's execution ticket and let the reads ride it:
  the line's `queues.execution.admissions` was 2 where `mongod` counts one
  more than its global grants (4 for one read, 8 for three). Each read now
  takes a ticket of its own (`test_a_collectionless_aggregate_takes_an_execution_ticket_for_each_read`).
  Closes RM-357.

#### Changed

- RM-355 now records what is left of execution admission control, with a
  gap test: a retryable write from a new client reads its session's history
  through two nested reads of `config.transactions`, which `mongod` counts in
  the write's line (3 execution admissions, 4 global `r`, 1 transition `w`, 1
  ingress admission and 8 interrupt checks more) and this server does not
  (`test_the_first_retryable_write_of_a_session_reads_its_history`).
