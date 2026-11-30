### Rust PG server: EXPLAIN prices a join whose WHERE restricts a side with an OR

An inner or LEFT hash join whose WHERE restricts one side with an OR printed
every cost as zero. The OR is that side's restriction, as in PostgreSQL's
`distribute_qual_to_rels`, and is now priced in its scan. A one-member IN
list is now the plain comparison parse analysis makes of it
(`transformAExprIn`), so it joins an equivalence class and is charged one
operator a row. Each plan was compared with PostgreSQL 15.20's.

#### Fixed

- `... join ... where (e.b = 'v1' or e.b = 'v2')` and `... left join ...
  where (e.a > 900 or e.a < 10)` print PostgreSQL's costs, rows and join
  order, also where the OR's side has an index on the join key that none of
  the OR's columns is in.
- `where e.a in (3)` over a join's key is the Nested Loop of two filtered
  scans that `e.a = 3` is.
- A lone scan, UPDATE or DELETE by `a in (3)` or `a not in (3)` is costed as
  `a = 3` or `a <> 3` (17.50 over 1000 rows, not 16.25).
- A self join whose WHERE fixes its key is priced as PostgreSQL's Nested
  Loop.
- A `<>` or NOT IN on a join's key no longer leaves the join unpriced.
- Nor does an `IS NULL` or a LIKE on a side with an index on its join key.

Fixes RP-1242 (tests/backlog/test_rp_explain_costs.py::test_plan[an inner join beside an or restriction of one side], tests/backlog/test_rp_explain_costs.py::test_plan[a left join beside an or restriction of its preserved key], tests/backlog/test_rp_explain_costs.py::test_plan[a one item in list over an inner join's key fixes its class])
Fixes RP-1408 (tests/backlog/test_rp_explain_costs.py::test_plan[a one item in list is one operator a row])
Fixes RP-1409 (tests/backlog/test_rp_explain_costs.py::test_plan[a self join whose where fixes the key])
Fixes RP-1410 (tests/backlog/test_rp_explain_costs.py::test_plan[a join whose where is a not equal on its key])
Fixes RP-1411 (tests/backlog/test_rp_explain_costs.py::test_plan[a null test of the side with the key's index])
