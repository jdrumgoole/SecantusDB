### Rust MongoDB server: `$indexStats` and an index drop follow the plan that ran

Where several indexes could serve a query, the server ran the plan mongod's
trial or plan cache picks, but `$indexStats` and the check for open cursors
used another: the planner's fixed preference.

#### Fixed

- `$indexStats` counts the index of the plan each command ran, for `find`,
  `count`, `distinct`, `aggregate`, `update`, `delete` and `findAndModify`.
  Fixes RM-927
  (tests/backlog/test_rm_040_split.py::test_index_stats_counts_the_trials_winner,
  tests/backlog/test_rm_040_split.py::test_index_stats_count_each_commands_winner).
- Dropping the index an open cursor's plan reads ends the cursor with 175
  when a trial chose that plan. The cursor ended early with no error,
  leaving documents out, and dropping an index it did not read killed it.
  Fixes RM-968
  (tests/backlog/test_rm_040_split.py::test_dropping_the_trials_winner_kills_its_cursor).
