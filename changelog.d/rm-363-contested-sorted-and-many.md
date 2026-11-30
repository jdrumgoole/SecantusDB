### Rust MongoDB server: contested sorted writes and writes of many report as mongod's

When two plans could serve a write, mongod tries them before it writes. The
Rust MongoDB server counted nothing for such a write under a sort, and counted
the trial's works as the write's own for a write of many.

#### Fixed

- A contested `update` or `findAndModify` under a sort counts in its `Slow
  query` line and profile entry what its plan examined, and its `execStats`
  matches mongod 8.2.11's. The `SORT` of a rooted `$or` under a write says
  `type: default`, as mongod's does.
- A contested `updateMany` or `deleteMany` reads its trial's results before its
  first write and counts only its own works in its UPDATE or BATCHED_DELETE; a
  cached plan runs under a `CACHED_PLAN`. A batched delete still yields, and
  can be interrupted, before each result its trial buffered.
  Fixes RM-363 in part
  (tests/backlog/test_rm_355_364.py::test_a_contested_sorted_update_counts_what_it_examined,
  tests/backlog/test_rm_355_364.py::test_a_contested_sorted_write_runs_as_its_trial,
  tests/backlog/test_rm_355_364.py::test_a_contested_write_of_many_works_past_its_trial,
  tests/backlog/test_rm_355_364.py::test_a_contested_write_of_many_runs_as_its_trial).
