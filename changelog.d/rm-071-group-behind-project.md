### A `$group` behind a field-keeping `$project`, explained in SBE

mongod 8.2.11 runs `[$match, $project, $group]`, the `$project` only keeping
fields, as one slot-based plan: a `GROUP` over the query, which takes the
`$project` as its projection (a `FETCH`, a collection scan or a covered
projection) and prints no stage for it. `secantusd-mdb` explained it as a
classic `$group` behind the `$cursor`; it now explains it as mongod does.

#### Fixed

- `explain` of a `$group` behind a `$project` that only keeps fields
  (part of RM-071, `tests/backlog/test_rm_071_group_behind_project.py`).
