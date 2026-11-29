### EXPLAIN of a join a WHERE constant fixes keeps its Nested Loop under a LIMIT and beside a second ON equality

`secantusd-pg` now prints the plan PostgreSQL 15 prints for an inner join
whose WHERE fixes a join key to a constant when the query also has a LIMIT
or OFFSET, or when the ON holds a further equality: the Nested Loop of the
two scans the constant filters, priced, instead of an unpriced Hash Join.

#### Fixed

- `explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 order
  by e.b limit 2` printed a `Hash Join` on `(e.a = k.a)` with every cost 0;
  it is now the Limit over the bounded Sort over the Nested Loop, `k` read
  through `Index Cond: (a = 3)`. The same holds with no ORDER BY, with an
  OFFSET, and for a LEFT join whose WHERE fixes its outer key under a
  LIMIT. The plan is the one without the LIMIT wherever PostgreSQL's
  fractional path choice takes the cheapest total path; a LIMIT smaller
  than the join's rows is left as it was.
- `... on e.a = k.a and e.b = k.b where e.a = 3` printed a `Hash Join` on
  both equalities; it is now the Nested Loop with `Join Filter: (e.b =
  k.b)`, written outer side first as PostgreSQL rebuilds the clause from
  its equivalence class, where the loop beats the hash and merge paths over
  the same filtered scans by `add_path`'s fuzzy cost comparison. A repeated
  equality is folded into its class.
- Fixes RP-1138 (`tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join under a limit is a nested loop]`,
  `test_plan[a class constant join beside a second on equality is a nested loop]`).
  Fixes RP-1314 in part (`test_plan[a join's on equality written twice beside a class constant]`):
  the repeated ON equality beside a class constant.
  Files RP-1320: the variants still unpriced -- a further equality that
  wins a hash join, orders the join or holds a constant, an aggregate over
  such a join, a LEFT join's ORDER BY under a LIMIT, and VERBOSE.
