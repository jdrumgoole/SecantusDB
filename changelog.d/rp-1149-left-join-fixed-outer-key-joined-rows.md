### Rust PG server: a LEFT JOIN whose WHERE fixes the outer key is PostgreSQL's plan however it is written

`explain select * from e left join k on e.a = k.a where e.a = 3` is now
the priced `Nested Loop Left Join` PostgreSQL 15 plans, its ON the `Join
Filter` and `k` read with the outer key's constant. So is the same join
where the WHERE also tests the nullable side (`k.b is null`), compares the
preserved side (`e.b <> 'x'`, `length(e.b) > 1`) or restricts the key
again (`e.a < 10`), and where either side is a Bitmap Heap Scan or the
nullable side an Index Only Scan. Where many outer rows make the hash join
cheaper, that is the plan. Before, each was an unpriced `Hash Left Join`
with every cost zero and no filter on the nullable side.

#### Fixed

- EXPLAIN of a two-table LEFT JOIN whose WHERE fixes the outer key, under
  `select *`, beside further WHERE clauses, over bitmap and index-only
  scans, under an ORDER BY, a LIMIT or a plain aggregate, and with VERBOSE.
  Fixes RP-1149 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key under select star], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside a test of the nullable side], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside an expression qual], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside a comparison of the preserved side], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key into a bitmap heap scan])
  Fixes RP-1320 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant left join sorted under a limit]).
  Fixes RP-966 in part (tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a left join whose where fixes its outer key]).
- A join on `varchar` keys whose WHERE fixes one printed the constant's
  filter on that side only.
  Fixes RP-1496 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed varchar outer key filters both scans], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant on a varchar key filters both scans])
- An inner join whose WHERE fixes the join key, one side read by a Bitmap
  Heap Scan, was unpriced.
  Fixes RP-1497 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join into a bitmap heap scan], tests/backlog/test_rp_explain_costs.py::test_plan[verbose of a class constant join into a bitmap heap scan])

#### Changed

- RP-1495 now holds what is left: such a LEFT JOIN beside a further ON
  clause, as an anti join, over keys of two types or under two different
  constants.
