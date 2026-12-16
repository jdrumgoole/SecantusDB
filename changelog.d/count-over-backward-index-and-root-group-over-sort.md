### `explain` of a `$count` over a backward index and of a whole-document `$group` over a `$sort` is mongod's

A `$count` or `$group` after a `$sort` the index serves backward explains as `mongod` 8.2.11 does, and a
`$group` that reads each document whole over a `$sort` is planned by the slot-based engine.

#### Fixed

- A `$count` over an index read backward (`{$sort: {y: -1}}`) kept a `FETCH` and
  examined every document (40, or 5 under a `$limit`); it is a bare `COUNT_SCAN`
  unpaged, a bare backward `IXSCAN` under its `SKIP` and `LIMIT` paged, and a
  `$count` over several points read backward is a bare backward `IXSCAN`, with
  no document examined.
- A `$group` over `$$ROOT` after a `$sort` (unpaged or paged) printed the
  classic plan; it prints mongod's slot plan, which carries the record slot
  through the sort (`sort [s4] [asc] [s1]`).
- Fixes RM-10022 (`tests/backlog/test_rm_limit_then_skip_plan.py::test_a_count_over_a_backward_index_or_a_whole_document_group_over_a_sort`).
- `tests/mongod_live/test_top_sessions_startup.py::test_a_member_counts_the_reapers_look`
  assumed every `mongod` restart counts as many commands as locks; one that loads the
  set's configuration first counts one more (CI failed twice, 3 against 2).
