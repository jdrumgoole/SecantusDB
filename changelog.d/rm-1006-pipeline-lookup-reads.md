### A `$lookup` with a `pipeline` no longer makes the query read whole documents

The Rust MongoDB server now works out what a `$lookup` with a `pipeline` reads
(its `let` variables and `localField`), so a later `$group` gets the narrow
query projection mongod 8.2 lists in `explain`.

#### Fixed

- `[{$lookup: {from, as, pipeline}}, {$group: {_id: "$a"}}]` projects
  `{a: 1, _id: 0}` in the query, as mongod 8.2.11 does.

Fixes RM-1006 (tests/backlog/test_rm_exclusion_listing.py::test_a_group_behind_a_pipeline_lookup_projects_its_fields)
