### Rust MongoDB server: exclusions in a row are one stage, as mongod's

Two or more exclusions in a row (`{$project: {b: 0}}` or `$unset`) are
merged when each names only top-level fields, as on mongod 8.2.11. A
`$lookup` on join fields behind them now runs in the slot-based engine.

#### Fixed

- Exclusions merge wherever they stand in a pipeline, in a `$facet`'s
  pipelines too, once the `$match`, `$skip` or `$limit` between them has
  moved. One with a path in it stays a stage of its own.
- `explain` lists the fields an exclusion drops before the paths it reaches
  into, and lists an `_id` path, which it showed as `_id: true`.
- `explain` lists a `$limit` behind a `$match` that cannot move ahead of a
  `$project` or `$set` where it was written.

Fixes RM-941 (tests/backlog/test_rm_exclusion_listing.py::test_adjacent_exclusions_are_merged,
tests/backlog/test_rm_exclusion_listing.py::test_which_exclusions_merge,
tests/backlog/test_rm_exclusion_listing.py::test_a_lookup_behind_merged_exclusions_runs_in_sbe).
Fixes RM-1003 (tests/backlog/test_rm_exclusion_listing.py::test_an_exclusion_lists_its_fields_before_its_paths).
Fixes RM-1004 (tests/backlog/test_rm_exclusion_listing.py::test_a_limit_stays_behind_a_match_that_cannot_move).
RM-1005, RM-1006 and RM-1007 are filed.
