### `serverStatus` counts the plan trials: `metrics.query.multiPlanner`

`secantusd-mdb` now reports mongod 8.2.11's `metrics.query.multiPlanner`.
It counts each trial of candidate plans that a read, a write or an `explain`
runs.

#### Added

- **The counters:**
  - `classicCount`: one per trial.
  - `classicNumPlans`: the candidate plans tried.
  - `classicWorks`: each trial's rounds times its candidates.
  - `classicMicros`: the time the trials took.
  - `stoppingCondition`: why each trial ended (`hitEof`, `hitResultsLimit`,
    `hitWorksLimit`).
  - Three histograms, with mongod's bounds.
- **Not used here:** `allPlansHitMemoryLimit` and `rateLimiter` are always 0,
  because this server's trial never runs out of memory and has no
  multi-planning limiter.
- **Compared with mongod 8.2.11:** the counts matched mongod's on 27 of 28
  commands. These covered:
  - the plan cache's inactive and active entries;
  - `explain` at every verbosity;
  - `count`, `distinct`, updates, deletes and `findAndModify`;
  - an aggregate's `$match`;
  - a rooted `$or`;
  - the sort-or-scan choice;
  - a trial of four plans.
- **The one mismatch:** a `$group` answered by a DISTINCT_SCAN. This server
  runs no trial there and caches no plan. It is filed as RM-989.
- Fixes RM-856
  (`tests/backlog/test_rm_found_2026_11_28_multiplanner_metrics.py::test_an_explain_at_query_planner_counts_its_trial_in_server_status`).

#### Fixed

- RM-610's explain test no longer measures wall time. In CI run 46605220923,
  mongod's own explain went from 0.91 ms to 3.21 ms between the two
  collection sizes, which failed the test even though neither server had
  changed.
- The test now counts instead, and the counts are exact. At 10,000 and at
  100,000 documents:
  - each server's trial counters match mongod's;
  - each server's WiredTiger cursor reads stay the same (mongod 202, this
    server 3,523).
- Fixes RM-728
  (`tests/backlog/test_rm_found_2026_11_13_contested_reads.py::test_a_contested_read_costs_what_it_returns`).
