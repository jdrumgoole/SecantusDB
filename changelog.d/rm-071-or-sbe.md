### An aggregate behind a top-level `$or` explains and runs in SBE

The Rust MongoDB server now pushes a `$group` or `$count` behind a
collection-scan `$or` into the slot-based engine, as mongod 8.2.11 does: a
`filter` of right-nested `||`s over the branches' `traverseF` programs, and
no `SUBPLAN` above the scan (a `find` keeps it).

#### Fixed

- `explain` of `[{$match: {$or: [...]}}, {$count: "n"}]` and of a `$group`
  behind such a `$match` reports `explainVersion: "2"` with mongod's
  `queryPlan` and `slotBasedPlan`, and its execution stats come from running
  that plan. RM-071 in part
  (tests/mongod_live/test_sbe_filtered_front_explain.py::test_filtered_front_explain_matches_mongod).
