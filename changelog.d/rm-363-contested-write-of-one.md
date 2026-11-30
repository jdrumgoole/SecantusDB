### Rust MongoDB server: a contested write of one counts its trial

When two indexes could serve an update or a delete of one document, mongod
tries both and runs the winner on to the end of the trial before the write
takes its first document. The Rust MongoDB server counted only as far as the
first match.

#### Fixed

- An unsorted `updateOne`, `deleteOne` or `findAndModify` whose plan is chosen
  by trial, or comes from the plan cache, counts in its `Slow query` line and
  profile entry the keys and documents the trial examined, as mongod 8.2.11's
  does (100, where this server counted 3). Its `execStats` matches mongod's
  too: the write stage counts only its own works, a cached plan runs under a
  `CACHED_PLAN`, and only an upsert works a plan its trial ran out again.
  Fixes RM-363 in part
  (tests/backlog/test_rm_355_364.py::test_a_contested_write_of_one_counts_its_trial,
  tests/backlog/test_rm_355_364.py::test_a_contested_write_of_one_runs_as_its_trial,
  tests/backlog/test_rm_355_364.py::test_a_contested_upsert_works_its_ended_plan_again).
