### EXPLAIN prices the plan a LIMIT picks for an ORDER BY over two analysed tables

`secantusd-pg` now runs its LIMIT join search over two tables that ANALYZE
has measured, as well as over tables never analysed. `explain select e.b,
k.b from e join k on e.a = k.a order by k.a limit 10` now prints PostgreSQL
15.20's plan to the cost: a `Merge Join` of `Index Scan using k_pkey on k`
and a Sort of `e`, `cost=65.10..65.71 rows=10`. Before, it printed an
unpriced Sort over a Hash Join.

#### Fixed

- Under a LIMIT with an ORDER BY, a join of two analysed tables was planned
  as though the search had declined it: a Sort over the join method chosen
  without the LIMIT, every node `cost=0.00..0.00`. The search now prices an
  analysed table from its statistics, as PostgreSQL does:
  - the join's rows from `eqjoinsel` over the keys' distinct counts, null
    fractions and most common values;
  - its merges' `mergejoinscansel` fractions from the key histograms;
  - each column's width from its measured `stawidth`;
  - its index scans from the measured correlation and distinct count.

  The resulting plans include a Merge Join over a backward index scan for a
  descending ORDER BY, a LEFT join, a self join merging two index scans, and
  a Nested Loop over a Materialize. The query's rows come back in that
  plan's order. An analysed table with a WHERE is still declined.
- Fixes RP-1099 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[an order by under a limit over a join is a merge join]`,
  `test_plan[an order by under a limit over analysed tables is a priced merge join]`).
