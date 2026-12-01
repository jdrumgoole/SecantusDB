### `explain` counts the winning plan's last work as mongod does

The winner of a multi-plan trial that ran out during the trial is worked
once more by mongod's executor, and `executionStages` now counts that work.

#### Fixed

- A winning plan that came to its end in its trial reported one `works`
  fewer than mongod 8.2.11. One whose trial ended on a full batch is
  unchanged. A `$cursor` that stops early now also counts the works of its
  plan's trial.
  Fixes RM-824 (`tests/backlog/test_rm_824_winner_works.py::test_the_winners_works_count_the_final_eof_run`).
- An `OR` stage reports `dupsTested` and `dupsDropped`.
  Fixes RM-955 (`tests/backlog/test_rm_824_winner_works.py::test_an_or_counts_the_duplicates_it_tested`).
- A `$cursor` whose batch came back short is counted as having run its plan
  to its end.
  Fixes RM-956 (`tests/backlog/test_rm_824_winner_works.py::test_a_short_batch_runs_the_cursors_plan_to_its_end`).

Files RM-957 (the order of the rejected plans of an `$or`).
