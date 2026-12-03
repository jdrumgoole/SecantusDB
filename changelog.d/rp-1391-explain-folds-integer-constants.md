### EXPLAIN folds integer arithmetic over constants

`secantusd-pg`'s EXPLAIN prints and prices a condition as PostgreSQL 15
plans it after `eval_const_expressions`: `e.a + 2 * 3 = e2.a` is `Hash
Cond: ((e.a + 6) = e2.a)`, and the folded `2 * 3` no longer costs an
operator a row.

#### Fixed

- Integer arithmetic over constants (`+`, `-`, `*`, `/`, `%` and a prefix
  sign over integer literals and their casts to `smallint` / `integer` /
  `bigint`) printed unfolded in a `Hash Cond`, `Join Filter`, `Filter`,
  `Sort Key` or `Index Cond` (`((e.a + (2 * 3)) = e2.a)`); it now prints
  as the constant it folds to, in the operator's type (`6`, `'-6'::integer`,
  `'6000000000'::bigint`, `'6'::numeric`). An overflow or a division by
  zero, which PostgreSQL raises while planning, is left as written.
- A join filter charged the folded operator: `e.b = e2.b and e.a + 2 * 3 <
  e2.a` cost 1920.00 where PostgreSQL's plan costs 1670.00.
- `k.a = 2 * 3` over an indexed `k.a` printed as the index scan's `Filter`;
  it is its `Index Cond: (a = 6)`, and `a in (2 * 3, 7)` is `Index Cond: (a
  = ANY ('{6,7}'::integer[]))`.
- Fixes RP-1391 (`tests/backlog/test_rp_explain_costs.py::test_plan[a join
  key's constant operand is folded]`, `[a join filter's constant operand is
  folded]`, `[a filter's constant operand is folded]`, `[an index key
  compared with a folded constant is its index condition]`, `[an IN list's
  folded constant member is in its array constant]`). Files RP-1937: a
  numeric or text operator over constants (`1.5 * 2`, `'v' || '1'`) is
  still printed unfolded.
