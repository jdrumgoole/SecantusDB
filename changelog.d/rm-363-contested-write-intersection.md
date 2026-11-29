### A contested write of many counts what it examined, an index intersection among its candidates

The Rust MongoDB server's `Slow query` line and profile entry for an
`update_many` or `delete_many` that mongod plans by trial now count the keys
and documents the winning plan examined, as mongod 8.2.11's do, when an index
intersection is among the candidates (`{a: 1, b: 2}` over indexes on `a` and
`b`). They counted none before.

#### Fixed

- A write of many whose candidate plans include an index intersection runs
  its trial through the plan cache, the trial running the filters itself, and
  its line carries `keysExamined`, `docsExamined` and `planSummary` (80 over
  400 documents, as mongod's).

Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_contested_update_counts_what_it_examined)
