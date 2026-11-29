### `min()` / `max()` bound a clustered collection's scan

A `find` hinted to the clustered key with `min()` / `max()` now explains
as mongod 8.2.11 does: a `CLUSTERED_IXSCAN` whose `minRecord` /
`maxRecord` are the given ends (`min` inclusive, `max` exclusive),
tightened by the filter's own `_id` bounds, with an end not given left
out of the plan.

#### Fixed

- `explain` of `find({_id: {$gt: 0}}).hint({_id: 1}).min({_id: 2}).max({_id: 4})`
  on a clustered collection printed `minRecord: 0`, `maxRecord: Infinity`;
  it is now `minRecord: 2`, `maxRecord: 4`.

Fixes RM-818 (tests/backlog/test_rm_clustered_explain.py::test_min_and_max_bound_the_clustered_scan)
