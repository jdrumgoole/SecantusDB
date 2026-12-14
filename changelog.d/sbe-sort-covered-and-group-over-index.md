### More of mongod's SBE explain shapes: a sort over a covered projection, and groups over an index

Under `queryFramework: "sbe"` the Rust MongoDB server now explains a blocking
sort over a covered projection of an index scan as the slot-based plan mongod
8.2.11 runs (`SORT` over `PROJECTION_COVERED`, or the projection over the sort
when there is a limit or a key the projection drops). An aggregate group over
an index now gets mongod's plan too: a covered projection under the `GROUP`
when the index holds every field the group reads, and a `FETCH` under it for a
dotted key or a `$$ROOT` key. A `$bucket` whose `groupBy` is a `$multiply` of
fields and numbers is compiled as `ExpressionMultiply`'s fast path, as the
`$add` was.

#### Fixed

- A `find` sorted over a covered projection, a group over an index that covers
  its fields, a group by a dotted key or `$$ROOT` under a `FETCH`, and a
  `$bucket` over a `$multiply` are explained, and counted at `executionStats`,
  as mongod does. Fixes RM-543
  (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_sort_over_a_covered_projection_is_mongods)
  and RM-071
  (tests/backlog/test_rm_057_084.py::test_explain_of_a_group_over_an_index_in_sbe,
  ::test_explain_of_a_bucket_over_an_expression_in_sbe). Both items stay open
  for the shapes their text still lists.

#### Changed

- The backlog tests' shutdown wait for the server they start is 120 s, not 20
  s. The server's close checkpoint syncs every table the module dirtied, one
  `F_FULLFSYNC` each: 4.7 s for 858 tables on an idle disk and 9-10 s beside
  other fsync-heavy work, as long as mongod 8.2.11 takes for the same stores.
