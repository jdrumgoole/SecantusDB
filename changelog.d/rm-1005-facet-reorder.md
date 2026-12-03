### A `$facet`'s pipelines are reordered in `explain` as mongod does

`explain` on the Rust MongoDB server now lists each `$facet` sub-pipeline
as mongod 8.2's optimizer leaves it: a `$match` (or the clauses of it that
read nothing the stage writes) and a `$skip` move ahead of a `$project`,
`$unset` or `$set`, as they already did in the top-level pipeline.

#### Fixed

- A `$facet`'s `$match` and `$skip` were listed behind the `$project` they
  follow; the sub-pipeline now goes through the same reordering as the
  pipeline itself.

Fixes RM-1005 (tests/backlog/test_rm_exclusion_listing.py::test_a_facets_stages_are_reordered)
Fixes RM-933 in part (tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_facets_matches_side_by_side_are_one): a `$facet`'s `$match`es side by side are listed as one
