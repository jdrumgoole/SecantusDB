### EXPLAIN pulls up a one-row constant subquery under a star, or with a constant WHERE

`secantusd-pg`'s EXPLAIN now pulls up two more kinds of FROM-less constant
subquery beside another FROM item, as PostgreSQL 15's
`pull_up_simple_subquery` does: one a `*` covers, and one with a WHERE of
constants.

#### Fixed

- `explain select * from e, (select 1 c) x` was a `Nested Loop` over
  `Seq Scan on e` and `Subquery Scan on x`. It is now `Seq Scan on e`, with
  `Output: e.a, e.b, 1` under VERBOSE. A `*` is written as each FROM item's
  columns in order, with the subquery's constants in its place, and
  `x.*` as the constants alone. A star over a join with USING or NATURAL
  still leaves the statement as written.
- `explain ... from e, (select 1 where false) x` printed a
  `One-Time Filter: false` on that Subquery Scan beside a scan of `e`. The
  subquery's WHERE is now the query's: a false or null one is the
  `Result` with `One-Time Filter: false` that replaces the relation, and a
  true one (`where 1 > 0`) folds away. A WHERE that reads a function or a
  column is still left as written.
- Fixes RP-1161 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[a one-row subquery under a star is pulled up]`,
  `test_plan[a one-row subquery with a false where is a one-time filter]`,
  and five scenarios beside them). The volatile-target case, which needs a
  two-way clauseless nested loop priced and ordered, stays open. Files
  RP-1984: an aggregate over a relation a false WHERE makes dummy is
  unpriced, and that relation's `Result` has no width when the query
  selects a constant.
