### A contested `distinct` counts what its plan examined

When two indexes (or their intersection) could serve a `distinct`, mongod
8.2.11 chooses by trial and its slow-query line and profile entry count the
keys and documents the winner examined. The Rust MongoDB server declined such
a plan and counted nothing; it now runs the trial through the plan cache, as
a `find` does, and counts the winner's read.

#### Fixed

- A `distinct` whose plan is contested reports `keysExamined` and
  `docsExamined` as mongod's does.

Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_contested_distinct_counts_what_it_examined)
