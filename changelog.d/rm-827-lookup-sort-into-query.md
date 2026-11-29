### A `$sort` beside a `$lookup` is explained as SBE

`explain` of an `aggregate` whose `$lookup` has a `$sort` in front of it,
or right behind it on a field other than the joined one, now lists the
plan mongod 8.2.11 builds: the `$sort` moved into the query and the
`$lookup` an `EQ_LOOKUP` over a `SORT` of the scan, in SBE, with mongod's
slot-based plan text.

#### Fixed

- A `$sort` right behind a `$lookup` moves ahead of it unless a sort key
  is the `$lookup`'s `as` (or a path above or below it), and a sorted
  query under a `$lookup` is built in SBE as a sorted `find` is.

- Fixes RM-827 in part (tests/backlog/test_rm_lookup_sbe.py::test_a_sort_after_a_lookup_moves_into_the_query); the item stays open for the other stages beside a `$lookup`.
