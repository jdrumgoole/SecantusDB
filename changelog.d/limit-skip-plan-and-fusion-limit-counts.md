### `explain` of a `$skip` that takes every document a `$limit` passes, and of a `$limit` behind a fusion

`explain` prints the plan `mongod` 8.2.11 runs for `[{$limit: n}, {$skip: m}]`
with `m >= n`, and counts the stages of a `$rankFusion` or `$scoreFusion`
before its closing `$sort` as `mongod` does when a `$limit` follows.

#### Fixed

- A `$skip` that takes every document the `$limit` ahead of it lets through
  explained as a `SKIP` of 2305843009213693951 and examined every document.
  It now explains as `LIMIT` 0 over `SKIP` of the smaller of the two over the
  scan, which examines none, and as `SKIP` over a `SORT` that keeps the
  skipped number behind a `$sort`. The query carries the empty limit as its
  own flag (`Shape::spent`, `plan::Query::spent`), since a limit of 0 reads
  as no limit; a read of the pipeline still skips past every document.
  What is left is the same pipeline in front of a stage the slot-based
  engine takes (`$group`, `$count`, `$lookup`), which keeps RM-10022 open
  (`tests/backlog/test_rm_limit_then_skip_plan.py`).
  Fixes RM-10022 in part
  (`tests/backlog/test_rm_limit_then_skip_plan.py::test_a_skip_past_a_limit_explains_as_a_limit_of_0_over_a_skip`).
- The stages of a `$scoreFusion` or `$rankFusion` before its closing `$sort`
  listed the `nReturned` of the documents a `$limit` behind it keeps (3)
  where `mongod` lists every document the `$sort` takes in (6); the `$sort`
  and what follows it keep the limit's count.
  Fixes RM-10031
  (`tests/backlog/test_rm_found_2026_12_14_rm10011.py::test_a_limit_behind_a_score_fusion_leaves_the_stages_before_it_their_counts`,
  `::test_a_limit_behind_a_rank_fusion_leaves_the_stages_before_it_their_counts`).
