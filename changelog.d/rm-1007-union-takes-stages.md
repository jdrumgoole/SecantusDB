### A `$match` or `$set` behind a `$unionWith` moves into both its sides

`explain` on the Rust MongoDB server now lists a `$match`, `$project`,
`$unset`, `$set`, `$addFields` or `$replaceRoot` that follows a
`$unionWith` ahead of it, with a copy at the end of its sub-pipeline, as
mongod 8.2 does. A `{$meta: "sortKey"}` at the end of a `$unionWith`'s
sub-pipeline now gives its documents the empty sort key, so a rank behind
the `$unionWith` ties them as mongod does rather than refusing them.

#### Fixed

- Fixes RM-1007 (tests/backlog/test_rm_exclusion_listing.py::test_a_set_moves_into_both_sides_of_a_union)
