### A contested aggregate that groups after a `$skip` or `$limit` counts what it examined

An `aggregate` that groups what a `$match` and a `$skip` / `$limit` read, over
a filter two indexes contest, now has its plan chosen by trial through the plan
cache, and its log line counts the keys and documents the winner examined, up
to the limit, as mongod 8.2.11's line does. Before, this server declined the
contested plan and its line counted nothing.

#### Fixed

- The read under such a pipeline stops at the front's skip plus limit, as
  mongod's LIMIT stage does: over 400 documents, 12 keys examined, not 80.

Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_contested_limited_group_counts_what_it_examined, tests/backlog/test_rm_355_364.py::test_a_contested_bounded_group_counts_its_trial)
