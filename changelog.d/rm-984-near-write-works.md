### Rust MongoDB server: `explain` counts the works of a write or count over a `$near`

An update, delete, findAndModify or count whose query is a `$near` now
reports mongod 8.2.11's work accounting in `explain`: the command stage's
`works`, `advanced`, `needTime` and `isEOF`, and the `saveState` /
`restoreState` its input goes through, ring by ring, as each document is
written.

#### Fixed

- The UPDATE, DELETE, BATCHED_DELETE or COUNT over a GEO_NEAR_2D or
  GEO_NEAR_2DSPHERE reported no work counts, and the stages below it no
  yields.

Fixes RM-984 (tests/backlog/test_rm_found_rm917.py::test_a_near_update_reports_its_works, tests/backlog/test_rm_found_rm917.py::test_writes_and_counts_over_a_near_report_their_works)
