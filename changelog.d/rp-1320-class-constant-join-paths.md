### EXPLAIN of a join a WHERE constant fixes is priced whichever join method wins

`secantusd-pg` now prints PostgreSQL 15's plan for a two-table inner join
whose WHERE fixes one or more of its ON equalities when a hash or merge join
on the other equalities is cheaper than the Nested Loop, when a second
equality has a constant too, and under an ORDER BY of a join key, a plain
aggregate or, for a select, VERBOSE. Each was an unpriced Hash Join on every ON equality.

#### Fixed

- `explain select d1.b from d1 join d2 on d1.a = d2.a and d1.b = d2.b where
  d1.a = 1` is a priced `Hash Join` on `(d1.b = d2.b)` alone, both scans
  filtered `(a = 1)`. The fixed equality may be written anywhere in the ON,
  and a further key may have a range or another such restriction of its own.
- Every ON equality with a constant filters both scans, in the order
  PostgreSQL keeps their classes: `... where e.a = 3 and k.b = 'v3'` is a
  Nested Loop with no Join Filter.
- An ORDER BY of a join key is read as PostgreSQL's pathkeys. Keys a
  constant fixes and repeats of one class are dropped, the `Sort Key` is the
  class's first member in the select list, and the merge join already in
  that order is the plan where it is cheaper than the Sort, a LIMIT above
  them counted.
- A plain aggregate over such a join is priced. VERBOSE of a select of one
  prints each node's `Output` and the join's `Inner Unique`, and ANALYZE
  counts its hash or merge join on one equality.
- Fixes RP-1320 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join whose further equality hashes]`,
  `test_plan[a class constant join sorted by its further equality's key]`,
  `test_plan[a class constant join whose further equality holds a constant]`,
  `test_plan[an aggregate over a class constant join with a further equality]`,
  and the scenarios marked `RP-1320:fixed` beside them). Still open there: a
  LIMIT smaller than the join's rows with no ORDER BY, an index on a further
  equality's column, equalities that share a member, and a third table.
- Beside an expression qual on the indexed side, the join keeps its priced
  Nested Loop.
  Fixes RP-1552 (`tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join with a further equality beside an expression qual]`).
- The `Join Filter` of such a Nested Loop swapped its operands when the
  right table was the outer side. PostgreSQL keeps them in FROM order.
  Fixes RP-1673 (`tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join's filter keeps its order with the right side outer]`).
- A join on several equalities beside a WHERE left all but one of them out
  of each scan's width.
  Fixes RP-1674 (`tests/backlog/test_rp_explain_costs.py::test_plan[a join on two keys scans both beside a where]`).
