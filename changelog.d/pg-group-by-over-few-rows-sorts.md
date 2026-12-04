### EXPLAIN of a GROUP BY over few rows draws PostgreSQL's GroupAggregate

`secantusd-pg` now draws a GROUP BY of counts over one table as a
`GroupAggregate` over a `Sort` where PostgreSQL finds the sorted path
cheaper than the hash table, for example when a WHERE equality leaves one
row. It used to print an unpriced `HashAggregate` in those cases.

#### Fixed

- `explain select e.b, count(*) from e where e.a = 3 group by e.b` printed
  `HashAggregate` with zero costs; PostgreSQL 15 prints `GroupAggregate
  (cost=17.51..17.53 rows=1 width=11)` over `Sort (Sort Key: b)` over the
  filtered scan, which is what the server now prints. The choice is
  `add_paths_to_grouping_rel`'s: the hashed path against a Sort of the
  cheapest path (an index scan included) and each index scan already in
  the keys' order.
- A key a WHERE constant fixes (`where e.b = 'v1' group by e.b`) has no
  pathkey: the Sort is by the other keys alone, and where every key is
  fixed the GroupAggregate is straight over the scan, as in PostgreSQL.
- An expression key under the Sort prints in parentheses in the Group Key
  and the Sort Key (`(upper(b))`), as PostgreSQL's `get_variable` prints
  a value read back from the plan below.
- Fixes RP-1160 (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by over a one-row filter is a group aggregate]`,
  with the costs pinned by `test_plan[a group by over a one-row filter prices the sort]`).
  Fixes RP-1165 in part (`test_plan[a group key a where constant fixes is a group aggregate]`);
  the same GROUP BY under an ORDER BY of its keys stays open there.
