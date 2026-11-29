### A field-reading `$group` behind `$limit` explains and runs in SBE

The Rust MongoDB server now builds mongod 8.2.11's slot-based plan for a
`$group` that reads top-level fields behind a `$skip` / `$limit`: the
dependency projection sits between the skip and the limit as a
`PROJECTION_SIMPLE` node that builds no SBE stage, and the skip and the
limit are two stages (`limitskip none`, `limit`).

#### Fixed

- `explain` of such a pipeline gave the classic `$cursor` shape; it now
  matches mongod's `queryPlan`, `slotBasedPlan` and SBE execution stats.
- `executionStats` of a `$group` whose `_id` is a `$mod` put every document
  in one null group: the SBE evaluator had no `mod` builtin. It now
  computes `genericMod`'s remainder, so the group counts match mongod.

Fixes RM-071 in part (tests/backlog/test_rm_057_084.py::test_explain_of_a_filter_sbe_runs_beyond_comparisons)
