### Rust MongoDB server: batching of `deleteMany` can be turned off

`batchUserMultiDeletes` is now a server parameter, as on mongod 8.2.11: true
by default, set at run time or with `--setParameter`. While it is off, a
`deleteMany` deletes and logs each document on its own, in its plan's order.

#### Fixed

- `batchUserMultiDeletes` was refused as unknown (72), and every `deleteMany`
  was batched. While it is off, each document gets its own `d` oplog entry, an
  error part-way through leaves the documents before it deleted,
  `serverStatus.batchedDeletes` counts nothing, and `explain` and the profiler
  report a `DELETE` stage.
  Fixes RM-914 (tests/backlog/test_rm_found_rm740.py::test_batching_user_multi_deletes_can_be_turned_off).
- A `deleteMany` from a collection that records pre-images, or in a
  transaction, was not batched but was reported as a `BATCHED_DELETE` stage.
  It is now a `DELETE`, with its yields and works counted as mongod counts
  them.
  Fixes RM-975 (tests/backlog/test_rm_found_rm914.py::test_a_delete_mongod_does_not_batch_is_a_delete_stage).
- A boolean server parameter set to a Decimal128 zero was stored as true. It
  is false, as on mongod.
  Fixes RM-978 (tests/backlog/test_rm_found_rm914.py::test_a_boolean_parameter_set_to_a_decimal_zero_is_false).
