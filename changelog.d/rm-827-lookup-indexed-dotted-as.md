### A `$lookup` over an indexed query, or with a dotted `as`, is explained as SBE

`explain` of an `aggregate` on the Rust MongoDB server now lists the plan
mongod 8.2.11 builds for a `$lookup` whose query a single-field index
serves (an `EQ_LOOKUP` over `FETCH` and `IXSCAN`, with the query's `$skip`
and `$limit`), and for one whose `as` is a path, with mongod's slot-based
plan text and `executionStats`.

#### Fixed

- A `$lookup` over an index-served query, and one with a dotted `as`, are
  no longer explained as a classic `$cursor` and `$lookup`.
- The plan text of a `$lookup` over an `$exists` filter numbers its frames
  as mongod does.

- Fixes RM-827 in part (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_over_a_query_an_index_serves_is_explained_as_sbe, tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_with_a_dotted_as_is_explained_as_sbe, tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_over_an_exists_filter_numbers_its_frames_as_mongod); the item stays open for the other stages beside a `$lookup`.
