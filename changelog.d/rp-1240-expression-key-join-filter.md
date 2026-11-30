### Rust PG server: EXPLAIN prices a join on an expression key beside an ON inequality

`EXPLAIN` of a two-table join on an equality over an expression, beside an
inequality or a `<>` in its ON (`e.b = e2.b || 'x' and e.a < e2.a`), printed
an unpriced Nested Loop. It now prints PostgreSQL 15's plan and costs: a
Merge Join or a Hash Join, inner or LEFT, with the equality as its `Merge
Cond` or `Hash Cond` and the rest as its `Join Filter`. A FULL join prints
PostgreSQL's Hash Full Join, as a merge full join cannot apply a join filter
(`select_mergejoin_clauses`): the filter is charged on each tuple the hash
clause passes, and scales the join's rows. A merge on several clauses beside
an inequality, which printed an unpriced Hash Join, is priced too.

#### Fixed

- Fixes RP-1240 (tests/backlog/test_rp_explain_costs.py::test_plan[a join on an expression key beside an inequality is a merge join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on an expression pair and a column pair beside an inequality is a merge join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on an expression key beside an inequality is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a full join on an expression key beside an inequality is a hash full join])
- The same where the WHERE holds the equality (`e join k on e.a < k.a where
  k.a = e.b::int`), a Hash Join with the ON's inequality its `Join Filter`.
  Fixes RP-1245 (tests/backlog/test_rp_explain_costs.py::test_plan[a where equality to a cast beside a join inequality is a hash join])
- A merge join on a column pair beside an ON inequality was drawn as an
  unpriced Hash Join since RP-1239: its sort keys were read from the whole
  ON, the inequality with them. Fixes RP-1372 (tests/backlog/test_rp_explain_costs.py::test_plan[a merge join on a column pair beside an inequality is priced])
- `EXPLAIN VERBOSE` of a hash or merge join beside an ON inequality printed
  no `Output` lists. Fixes RP-1373 (tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a hash join beside an on inequality])
- Filed RP-1374 (an OR in the ON beside the equality) and RP-1375 (a LIMIT
  with no ORDER BY over a join), and added EXPLAIN ANALYZE's counts for a
  hash join with a join filter to RP-390.
