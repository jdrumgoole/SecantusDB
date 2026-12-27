### `explain` of a `$group` beside a `$lookup` over an index scan or a covered projection is mongod's SBE plan

A `$group` in front of a `$lookup` over an index scan or range, over a covered `$project`, or over a filtered scan, and a `$group` behind the join as well, are explained as the one SBE plan mongod 8.2.11 runs (`GROUP`, `EQ_LOOKUP`, `GROUP`) instead of as classic stages.

#### Fixed

- The groups an index front reads are the join's outer side, a covered `$project` is a `PROJECTION_COVERED` of its fields, and a field a group reads that the projection drops, or that the groups lack, is the plan's shared `Nothing` slot.
- The join's frame ids count the ones a `$group`'s `$avg` and the query's filter took.

- Fixes RM-10084 (tests/backlog/test_rm_827_lookup_shapes.py::test_a_group_beside_a_lookup_over_an_index_front_is_one_sbe_plan); a `$project` that no covered scan serves and a `$count` behind the join stay open in the item.
