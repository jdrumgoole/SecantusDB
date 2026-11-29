### A `$group` over an `_id` range of a clustered collection is explained as mongod's SBE clustered scan

`explain` of `[{$match: {_id: {$gt: 1}}}, {$group: ...}]` on a collection
made with `clusteredIndex` now answers as mongod 8.2.11 does: one top-level
`queryPlanner` whose `queryPlan` is `GROUP <- CLUSTERED_IXSCAN` (`minRecord`,
`maxRecord`, the filter the range leaves), over a slot plan whose `scan`
is bounded by two RecordId constants (`minRecordIdSlot` /
`maxRecordIdSlot`), reading only the documents in the range.

#### Fixed

- The Rust MongoDB server explained such a pipeline as the `find`'s plan
  under a `$cursor` stage with a separate `$group`. It now builds the slot
  plan mongod builds, with the range's RecordIds in the environment, a
  residual filter that reads its fields with `getField` from the record,
  and a lone `$skip` or `$limit` after the scan.

Fixes RM-820 (tests/backlog/test_rm_clustered_explain.py::test_a_group_over_an_id_range_scans_the_clustered_range)
