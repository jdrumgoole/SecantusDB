### Rust MongoDB server: an `$expr` that fails while a plan is chosen fails the command

When several indexes could serve a query, mongod 8.2.11 tries the plans
before the command runs, and an `$expr` that fails on a document one of them
reads fails the command there, before a write changes anything. This
server's trial took that document for one that did not match, and so could
write where mongod refuses. It now runs an `$expr` in the trial as mongod
does, whatever the query's sort, over only the documents its plans reach.

#### Fixed

- Reads, writes and `explain` fail under `error while multiplanner was
  selecting best plan :: caused by ::` alone, where they answered, wrote, or
  named their executor. A sorted update or `findAndModify` whose trial ends
  before the failing document now succeeds. A query whose cached plan fails
  as it is checked sends the error with no prefix.
  Fixes RM-937
  (tests/backlog/test_rm_found_2026_11_30_rm363.py::test_an_expr_that_fails_in_the_trial_fails_a_write_of_one,
  tests/backlog/test_rm_found_2026_12_01_rm937.py::test_an_expr_that_fails_in_a_trial_fails_the_command,
  tests/backlog/test_rm_found_2026_12_01_rm937.py::test_an_expr_that_fails_in_the_cached_plan_has_no_prefix,
  tests/backlog/test_rm_found_2026_12_01_rm937.py::test_a_trial_reads_the_commands_variables).
- An update or delete of one document whose `$expr` fails on a document
  before the match no longer drops the error and writes the match, and a
  `findAndModify` no longer fails on a document past its match.
  Fixes RM-1029
  (tests/backlog/test_rm_found_2026_12_01_rm937.py::test_a_write_of_one_reads_to_its_match_and_no_further).
