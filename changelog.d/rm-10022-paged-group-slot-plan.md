### Rust MongoDB server: a `$group` or `$count` over a paged index scan or a `$sort` with a limit explains as mongod's slot plan

A `$group` or `$count` behind a `$match` on an indexed field with a `$limit`
and `$skip`, and one behind a `$sort` with a `$limit`, `$skip` or both,
printed the classic plan alone, with no `GROUP`. mongod 8.2.11 plans them in
its slot-based engine, so `explain` now prints that plan and runs it.

#### Fixed

- Over an index scan, a group that reads a field is `GROUP` over `LIMIT`
  over the dependency projection over `FETCH` over `SKIP` over `IXSCAN`,
  its slot program an `nlj` of an `ixseek` and a `seek` of each document
  under a `limit`. A `$limit` ahead of a `$skip` that takes every document
  it passes (`LIMIT` 0 over `SKIP`) is the same plan with a limit of 0.
- A `$count`, which reads no field, has no `FETCH`: a bare `IXSCAN` under
  its `SKIP` and `LIMIT`, a `limitskip` over an `ixseek`, and no document
  examined where this server fetched the documents it counted.
- Over a `$sort` with a limit, a skip or both, the group is over the `SKIP`
  over the `SORT`, whose top-k is the skip and limit together; the scan
  reads the sort's fields and the group's, in name order, and the sort
  carries the group's.

Fixes RM-10022 in part (tests/backlog/test_rm_limit_then_skip_plan.py::test_a_paged_group_over_an_index_scan_is_planned_by_the_slot_based_engine,
tests/backlog/test_rm_limit_then_skip_plan.py::test_a_paged_group_over_a_sort_is_planned_by_the_slot_based_engine).
The sort with both a skip and a limit is checked on Linux x86_64 only, where
mongod numbers the skip's slot before the limit's. What is left (a count over
an index scan of several intervals, a group that reads each document whole,
a sort the index serves, and a sort with no limit) stays in RM-10022.
