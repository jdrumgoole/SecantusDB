### `explain` of a `$limit` then a `$skip` past it, in front of a `$group`, `$count` or `$lookup`, prints mongod's plan

`[{$limit: 5}, {$skip: 9}, {$group: ...}]` (and a `$count` or `$lookup` behind
the pair) explains as `LIMIT` 0 over `SKIP` 5 over the collection scan, with
mongod's slot-based plan and the 5 documents it examines.

#### Fixed

- The slot-based plans of those stages printed a `SKIP` of 2305843009213693951
  and examined all the documents; the query in front of them now carries the
  spent limit as a limit of 0 (`sbe::Front::spent`), as the classic plans did
  since the previous release.
- Fixes RM-10022 for a collection scan
  (`tests/backlog/test_rm_limit_then_skip_plan.py::test_a_skip_past_a_limit_in_front_of_a_group_explains_as_a_limit_of_0_over_a_skip`).
  The same pair over a paged index scan or a `$sort`, which this server does
  not plan with the slot-based engine for a limit and a skip either, stays
  open under RM-10022.
