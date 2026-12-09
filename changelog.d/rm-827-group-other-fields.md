### A `$lookup` before a `$group` on other fields is explained in SBE

The Rust MongoDB server now explains a `$lookup` followed by a `$group`
that reads fields besides the join's local field as mongod 8.2 does, in
the slot-based engine: the scan reads the group's fields, the projection
under the join keeps them, and each join's output has them read in turn.

#### Fixed

- `explain` of `[$lookup, {$group: {_id: "$b", ...}}]` (and the same
  over several joins) printed a classic `$cursor` and `$lookup` where
  mongod 8.2.11 prints an SBE plan.

Fixes RM-827, in part (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_before_a_group_on_other_fields_is_explained_as_sbe)
