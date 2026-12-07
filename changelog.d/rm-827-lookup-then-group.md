### A `$lookup` followed by a `$group` or `$count` is explained in SBE

`explain` of a pipeline whose `$lookup` is followed by a `$group` on its
local field, or by a `$count`, now shows mongod 8.2.11's slot-based plan:
a projection of the local field under the hash join, and the group over
the joined object, with the same `executionStats`.

#### Fixed

- Fixes RM-827 in part (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_before_a_group_is_explained_as_sbe).
