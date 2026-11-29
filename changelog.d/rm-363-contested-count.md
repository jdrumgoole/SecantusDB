### A contested `count` counts what its plan examined

When two indexes could serve a `count`'s query, mongod 8.2.11 chooses by
trial and its slow-query line and profile entry count the keys and
documents the winner examined. The Rust MongoDB server declined such a plan
and counted nothing; it now tries the candidates through the plan cache, as
a `distinct` does, and counts the winner's read.

#### Fixed

- A `count` whose plan is contested reports `keysExamined` and
  `docsExamined` as mongod's does.

Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_contested_count_counts_what_it_examined)
