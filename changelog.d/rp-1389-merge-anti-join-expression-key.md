### EXPLAIN prices an anti join that merges on an expression

A LEFT join whose WHERE keeps only its unmatched rows, joined on an
expression of the nullable side that costs more than one operator
(`e left join e e2 on e.a = e2.a + 1 + 1 where e2.a is null`), is a
`Merge Anti Join` in PostgreSQL: it sorts both inputs and merges them,
which beats hashing the costlier expression. The Rust PostgreSQL server's
EXPLAIN now weighs that path as PostgreSQL does and prints it with its
costs, where before it printed an unpriced `Nested Loop Anti Join`.

#### Fixed

- `secantus-pgplan` (`joincost::merge_anti_join_sorted`) / `secantus-pg`
  (`hash_anti_join_of`, `price_merge_join`): the anti join's paths now
  include `sort_inner_and_outer`'s merge, made before the nested loops and
  the hash join. As in `initial_cost_mergejoin` the outer input is read
  whole, and as in `final_cost_mergejoin` every clause being a merge
  clause sets `skip_mark_restore`: nothing rescanned and no Material. It
  is weighed where neither key leads an index and the ON is one clause;
  over two columns `mergejoinscansel` bounds the inner read.
  Fixes RP-1389 (tests/backlog/test_rp_explain_costs.py::test_plan[an anti join on a costlier expression key is a merge anti join]),
  with `joincost::tests::a_merge_anti_join_skips_mark_and_restore`.
- Filed RP-1930 (the merge over a second clause) and RP-1931 (the merge
  reading a primary key presorted), both still unpriced.
