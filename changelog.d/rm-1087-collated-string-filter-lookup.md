### A `$lookup` under a collation behind a string filter is explained as SBE

The Rust MongoDB server's `explain` of an aggregation whose `$lookup` runs
under the command's collation behind a `$match` that compares strings now
gives mongod 8.2's slot-based plan, where it gave a classic `$cursor` and
`$lookup`.

#### Fixed

- A string comparison in the query under the `$lookup` takes the collator
  (`(move(l2.0) ==[s4] "X")`), its slot the next free one when the first
  such comparison is built; the join and a sort reuse it. An `$in` of
  strings and numbers is built too.
- Fixes RM-1087 (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_behind_a_string_filter_under_a_collation_is_explained_as_sbe, tests/backlog/test_rm_lookup_sbe.py::test_a_string_filter_under_a_collation_is_planned_under_the_lookup_as_mongod)
