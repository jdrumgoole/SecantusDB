### A `$group` after a `$lookup` over a covered `$project` that drops the group's field is explained as mongod runs it

`[$match {a: 3}, $project {a: 1, _id: 0}, $lookup on a, $group {_id: "$k"}]`
over an index on `a` is one slot-based plan in mongod 8.2.11, with a shared
`Nothing` environment slot for the field the projection dropped. `explain` on
the Rust MongoDB server now reports that plan instead of classic stages.

#### Fixed

- Fixes RM-10085 (tests/backlog/test_rm_827_lookup_shapes.py::test_a_group_after_a_lookup_on_a_field_a_covered_projection_drops)
