### A FULL JOIN on an expression key is a priced merge or hash full join

`secantusd-pg` plans `a FULL JOIN b ON a.x = b.y + 1` as PostgreSQL 15
does: a Merge Full Join of two Sorts or a Hash Full Join, whichever
`add_paths_to_joinrel` finds cheaper, with PostgreSQL's costs, and the
rows come back in that plan's order.

#### Fixed

- EXPLAIN drew a FULL join on an equality over an expression as an
  unpriced `Nested Loop Full Join` with the ON as its `Join Filter`. It is
  now priced over both sides' paths, each side outer in turn: the merge of
  both inputs sorted (both read whole, as a FULL merge is), a merge over a
  side read in key order through its B-tree, and each side hashed. The
  merge's `Merge Cond` and Sort keys print the expression, and EXPLAIN
  ANALYZE counts the sides, the Hash's buckets and each Sort's method and
  memory.
- Over a table never analysed, a FULL join on an expression key ran as a
  nested loop, so its NULL-extended rows came back in another order than
  PostgreSQL's merge returns them; it now runs the merge or hash full
  join its plan prints.
- A merge or hash join's tuples are counted as `approx_tuple_count` counts
  them, the selectivity multiplied first: over two tables never analysed
  the old order rounded 8064.500000000001 down, and the merge's total cost
  printed 326.99 for PostgreSQL's 327.01.
- EXPLAIN VERBOSE of a two-table FULL JOIN printed no `Output` lines.
- EXPLAIN VERBOSE of a join on an expression of one side equal to the
  other side's unique column printed no `Inner Unique: true`.
- Fixes RP-1297 (`tests/backlog/test_rp_explain_costs.py::test_plan[a full join on an expression key is a merge join]`,
  `test_full_join_on_an_expression_key_returns_the_merges_order`).
  Fixes RP-1354 (`tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a two-table full join]`).
  Fixes RP-1355 (`tests/backlog/test_rp_explain_costs.py::test_plan[an expression key against a primary key is inner unique]`).
  Files RP-1356: a FULL join on a column key over analysed tables is
  still unpriced.
