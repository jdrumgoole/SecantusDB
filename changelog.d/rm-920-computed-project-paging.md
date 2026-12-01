### Rust MongoDB server: a computed `$project` behind paging stays in the pipeline

An aggregate whose query skips or limits now leaves a `$project` that
computes a field to the pipeline, as mongod 8.2.11 does, and chooses its
engine by the same rule.

#### Fixed

- A computed `$project` with a `$limit` or a non-zero `$skip` on either side
  of it is explained as a `$cursor` of the fields it reads and a `$project`.
  A `$lookup` or `$group` after it runs in the classic engine. A `$project`
  of a path is taken into the query behind a `$sort` too.
- Under `queryFramework: "sbe"`, a computed `$project` behind a `$sort` runs
  in SBE.
- The fields the query reads for a `$project` left in the pipeline are
  mongod's for a computed `_id`, a path inside `_id`, and a field computed
  inside another.
- `explain` lists a `$lookup` on join fields in mongod's order, and an array
  holding an expression as that array, not a `$const`. A nested projection
  lists the fields it keeps first at each level.

Fixes RM-920 (tests/backlog/test_rm_computed_project_paging.py::test_a_computed_project_behind_paging_stays_in_the_pipeline).
Fixes RM-1067 (tests/backlog/test_rm_computed_project_paging.py::test_a_join_on_fields_is_listed_in_mongods_order).
Fixes RM-1068 (tests/backlog/test_rm_computed_project_paging.py::test_a_projection_is_listed_as_mongod_lists_it).
Fixes RM-1069 (tests/backlog/test_rm_computed_project_paging.py::test_a_computed_project_reads_mongods_fields).
