### EXPLAIN of a join of two large tables prints PostgreSQL's parallel plan

`secantusd-pg`'s EXPLAIN of an inner join of two tables past
`min_parallel_table_scan_size` now weighs the parallel plan as PostgreSQL 15
does, and prints the `Gather` over a `Parallel Hash Join` of two `Parallel
Seq Scan`s, with its workers and costs, where that is the cheaper plan.

#### Fixed

- `explain select big.b, w.b from big join w on w.a = big.a` (20,000 rows
  each of 600 and 900 bytes) printed the serial `Hash Join (cost=3660.00..
  12750.00)`; PostgreSQL prints `Gather (cost=2931.71..7662.69)`, `Workers
  Planned: 1`, over a Parallel Hash Join whose shared hash table fits the
  participants' combined `hash_mem` in one batch. The partial paths of both
  join orders are priced (`compute_parallel_worker`, `get_parallel_divisor`,
  the partial merge, nested loop, Parallel Hash and per-participant hash
  joins, `add_partial_path`), and the Gather (`cost_gather`) is weighed
  against the serial plan as `add_path` does. `max_parallel_workers_per_gather`,
  `min_parallel_table_scan_size`, `parallel_setup_cost`, `parallel_tuple_cost`,
  `parallel_leader_participation`, `enable_parallel_hash` and a table's
  `parallel_workers` storage parameter are read; the JSON, YAML and XML
  formats print `Parallel Aware`, `Workers Planned` and `Single Copy`.
  A join with a partial path in a shape not yet modelled (a LEFT join,
  among others) is left unpriced rather than drawn as a serial plan
  PostgreSQL would not choose.
- Fixes RP-1706 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[a join of two large tables is parallel]`
  and fourteen scenarios beside it); its LEFT joins, aggregates, sorts,
  single-table scans, joins of more tables and EXPLAIN ANALYZE stay open.
