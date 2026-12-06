### A `$lookup` under a collation runs in SBE behind a filter, paging or a sort

The Rust MongoDB server now explains an `aggregate` with a `$lookup` behind a
`$match`, `$skip`, `$limit` or `$sort` under the command's collation as
mongod 8.2.11 does: in SBE, the collator's slot the first after the scan's
and each sort key a `collComparisonKey`, instead of a classic `$cursor` and
`$lookup`.

#### Fixed

- Fixes RM-1062 (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_behind_a_query_under_a_collation_is_explained_as_sbe,
  tests/backlog/test_rm_lookup_sbe.py::test_a_query_under_a_collation_is_planned_under_the_lookup_as_mongod).
  A filter comparing a string, an index seek, a projection and a dotted sort
  key under a collation stay classic: filed as RM-1087.
