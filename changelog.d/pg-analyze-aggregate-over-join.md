### EXPLAIN ANALYZE counts the join under an ungrouped aggregate

`secantusd-pg`'s `EXPLAIN ANALYZE` of an aggregate over a two-table join
now prints what running the join counted, as PostgreSQL 15 does, rather
than leaving every node below the Aggregate bare.

#### Fixed

- `explain (analyze) select count(*) from d1 join d2 on d1.b = d2.b`
  printed only the Aggregate's `actual rows`; the Hash Join, its scans and
  its Hash (`Buckets`, `Batches`, `Memory Usage`) are now counted, and so
  are a Nested Loop Anti Join's probes (`loops`, `Heap Fetches`) and its
  outer scan's `Rows Removed by Filter` under an Aggregate.
- Fixes RP-1675 (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of an aggregate over a hash join]`,
  `test_plan[analyze of an anti join under an aggregate]`).
