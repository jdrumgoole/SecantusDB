### A `$lookup` beside one other stage is explained as mongod 8.2.11 runs it

`explain` of a `$lookup` beside a `$project`, `$addFields`, `$unwind`,
`$group`, `$sort`, `$limit` or `$skip`, over a collection scan, an index scan
and a covered projection, now matches `mongod` in 304 of the 360 explains
(180 pipelines, two verbosities) RM-827's matrix measures; 169 differed
before. The 56 that still differ are named by the gap tests of RM-827,
RM-10084 and RM-10085.

#### Fixed

- A `$unwind` of a path no join wrote, behind a `$lookup`, left the join a
  classic stage; it is SBE with the `$unwind` classic behind the `$cursor`.
- A `$project` after a `$lookup`, behind a front `$project` that keeps or
  computes fields, left the join classic.
- `[$sort, $lookup, $sort]`: the `$sort` that moved ahead of the join now
  meets the one it overrides and the optimizer's erasure applies.
- A `$group` after a `$lookup` over an index scan, a range or a covered
  projection is built (the seek under the join was declined).
- The executionStats of a classic `$lookup` with no `pipeline` (behind a
  stage that is not pushed) report `totalDocsExamined`, `totalKeysExamined`,
  `collectionScans` and `indexesUsed`.

RM-827 stays open for the shapes its gap test
(`tests/backlog/test_rm_827_lookup_shapes.py`) names; two shapes are split
off as RM-10084 (a `$group` beside a join over an index or covered front,
and group-join-group) and RM-10085 (a group on a field a covered projection
drops). The matrix is `tests/mongod_live/test_lookup_pushed_matrix.py`.
