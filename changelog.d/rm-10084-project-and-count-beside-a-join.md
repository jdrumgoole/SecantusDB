### A `$project` in front of a `$group` and a join, and a `$count` behind it, explained as one SBE plan

mongod 8.2.11 runs `[$match, $project, $group, $lookup]`, where the
`$project` only keeps fields, and `[$match, $group, $lookup, $count]` as one
slot-based plan (`GROUP` and `EQ_LOOKUP`). `secantusd-mdb` now explains them
the same way: the query is planned with the `$project`'s projection (a
`FETCH` unless an index covers it), the projection is no stage of the plan,
and a `$count` behind the join is a second `GROUP` with its `$project` left
classic. A `$project` in front of a `$group` also keeps the group from a
`DISTINCT_SCAN`, whether or not it keeps `_id`, as on mongod.

#### Fixed

- `explain` of a `$group` and a `$lookup` behind a field-keeping `$project`,
  over a fetch, a collection scan or a projection that keeps `_id`, and of
  a `$count` after the join. Fixes RM-10084
  (`tests/backlog/test_rm_827_lookup_shapes.py::test_a_group_beside_a_lookup_over_an_index_front_is_explained_as_mongod_does`).
- A `$group` behind a `$project` is no longer read with a `DISTINCT_SCAN`
  (`tests/mongod_live/test_lookup_pushed_matrix.py`, `still__project_covered_no_accumulator`).
