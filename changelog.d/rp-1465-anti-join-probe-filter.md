### Rust PG server: EXPLAIN prices an anti join that probes a primary key beside a join filter

`explain select * from e left join k on k.a = e.a and k.b <> e.b where
k.a is null and e.a < 5` now prints PostgreSQL's plan:
`Nested Loop Anti Join (cost=0.28..42.72 rows=1 width=14)` over `Index
Scan using k_pkey on k`, whose `Filter: (b <> e.b)` is the join filter
moved into the probe. Before this change the plan was a `Hash Anti Join`
with every cost printed as zero.

#### Fixed

- A join filter that reads the anti join's nullable side moves into the
  parameterized index scan as that scan's `Filter`. The scan pays the
  filter's operators on each row it fetches, and its rows include the
  filter's selectivity. The filter is not an index qual, so the nested
  loop charges an outer row that finds no match the whole probe
  (`final_cost_nestloop` without `has_indexed_join_quals`). Past the
  crossover, hashing the nullable side is still chosen, as in
  PostgreSQL. An ON filter that reads only the preserved side stays
  unpriced; RP-1465 now covers only that case.
  Fixes RP-1465 in part
  (`tests/backlog/test_rp_explain_costs.py::test_plan[an anti join probing a primary key beside a join filter is priced]`).
