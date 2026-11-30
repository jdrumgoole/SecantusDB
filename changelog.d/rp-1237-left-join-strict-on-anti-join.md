### A LEFT join whose ON rejects NULLs in the column its WHERE tests `IS NULL` is a priced anti join

`EXPLAIN` of a LEFT join whose WHERE keeps only the NULL-extended rows now
prints PostgreSQL's anti join, with its costs and rows, wherever the ON is
strict in a column the WHERE tests `IS NULL`. Before, only a test of the
join key counted.

#### Fixed

- `explain select * from e left join e e2 on e.a = e2.a and e2.b = 'v1'
  where e2.b is null` printed an unpriced `Hash Left Join` with `Filter:
  (e2.b IS NULL)`. PostgreSQL 15 prints `Hash Anti Join (cost=18.75..45.49
  rows=900 width=14)`, because the ON's `e2.b = 'v1'` is strict in `e2.b`
  and `reduce_outer_joins` makes the join `JOIN_ANTI`. The planner now
  records which nullable-side columns the ON conjuncts pushed into that
  side's scan are strict in (`=`, `<>`, `<`, `<=`, `>`, `>=`, `IN`,
  `IS NOT NULL`), so a subquery's or a view's own WHERE does not count. A
  `<`, `<=`, `>`, `>=` or `<>` join filter that reads the column counts
  too.
- The hash anti join now prices its join filters. Their selectivity goes
  into both the semi and the inner selectivity, a `<>` taking
  `neqjoinsel`'s JOIN_ANTI share (the left operand's non-NULL fraction),
  and their operators are charged on each row the join keeps. A nested
  loop anti join now prices a `<`, `<=`, `>` or `>=` join filter as well
  as a `<>`.
- Several `IS NULL` tests of the nullable side, one of them on a column
  the ON is strict in, are all absorbed by the anti join, as in
  PostgreSQL. A column that only the absorbed tests read is no longer
  counted in the nullable scan's width.
- Fixes RP-1237 in part
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a left join whose on restricts the nullable column its where tests is an anti join]`,
  `test_plan[a left join whose join filter reads the nullable column its where tests is an anti join]`,
  `test_plan[a left join whose on tests the nullable column is not null is an anti join]`,
  `test_plan[a left join whose <> join filter reads the nullable column its where tests is an anti join]`,
  `test_plan[a left join on an inequality alone reading its tested column is an anti join]`,
  `test_plan[an anti join carries no column only its absorbed is null reads]`,
  `test_plan[a left join whose where tests two nullable columns is null is an anti join]`).
  Still open: the anti join on two hash clauses is not priced.
  Files RP-1358: a LEFT join to a filtered subquery or view, tested
  `IS NULL` on the filtered column, is unpriced, and the view's plan
  loses its Hash Cond.
