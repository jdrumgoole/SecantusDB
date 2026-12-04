### Rust PG server: EXPLAIN prices an anti join that probes an index of repeated values

`explain select * from e left join kx on kx.a = e.a where kx.a is null
and e.a < 5`, over a non-unique index `kx_a` holding each value ten
times, now prints PostgreSQL's plan: `Nested Loop Anti Join
(cost=0.28..23.34 rows=4 width=14)` over `Index Scan using kx_a on kx
(cost=0.28..8.43 rows=10 width=7)`. Before this change the plan was a
`Hash Anti Join` with every cost printed as zero.

#### Fixed

- The nullable side of an anti join is weighed as PostgreSQL's
  `set_base_rel_consider_startup` marks it (`consider_param_startup`):
  `add_path` compares its parameterized probes' startup costs as well as
  their totals. A bitmap probe cheaper in total no longer displaces an
  index probe that is cheaper to start. For an anti join the index probe
  is often the cheaper loop, because the loop pays the probe's startup on
  every outer row but only part of its run. Before, only the bitmap probe
  was kept. The loop over it was then the cheapest path, and that loop
  is not drawn, so the join went unpriced. The
  index-only, expression-key and EXPLAIN ANALYZE forms now match
  PostgreSQL too.
  Fixes RP-1467
  (`tests/backlog/test_rp_explain_costs.py::test_plan[an anti join probing an index of repeated values is priced]`).
