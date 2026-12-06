### `count` on a view over a `$ne` or `$nin` index scan explains as mongod's `ixscan_generic`

A `FETCH` over an index scan whose intervals are not all points
(`{b: {$ne: 1}}`, `$nin`) under a group that reads no field now runs as
mongod 8.2.11's slot-based plan: an `nlj` of an `ixscan_generic` over the
index bounds and a `limit 1` `seek`, with its `keysExamined`, `seeks`,
`numReads` and `keyCheckSkipped` as mongod counts them.

#### Fixed

- Fixes RM-861 (tests/backlog/test_rm_found_2026_11_29_rm831.py::test_count_on_a_view_over_range_intervals_runs_ixscan_generic)
