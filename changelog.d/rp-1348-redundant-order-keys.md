### Rust PG server: EXPLAIN drops an ORDER BY key a WHERE constant fixes

EXPLAIN on the Rust PostgreSQL server now treats an ORDER BY column that a
WHERE equality to a constant fixes as PostgreSQL's planner does
(`pathkey_is_redundant`): a one-table select ordered only by such columns
prints its scan with no Sort, priced, the column kept as a resjunk entry of
the scan's width and of VERBOSE's `Output`; one ordered by such a column
beside others sorts by the others alone, over one table or a two-table join,
and the join's Sort is priced and counted under ANALYZE.

#### Fixed

- `explain select e.b from e where e.b = 'v1' order by e.b` prints the Seq
  Scan alone (cost=0.00..17.50), and `select * from k where a = 5 order by a`
  the Index Scan alone (cost=0.28..8.29), where each printed a Sort over it.
- `... order by b, a` with `b` fixed prints `Sort Key: a`, and a join's
  `order by e.b, k.b` with `e.b` fixed a priced `Sort Key: k.b` over the Hash
  Join, as PostgreSQL 15.20 does.

Fixes RP-1348 (tests/backlog/test_rp_explain_costs.py::test_plan[a single table's order by a column a where fixes sorts nothing], tests/backlog/test_rp_explain_costs.py::test_plan[an index scan's order by the key a where fixes sorts nothing], tests/backlog/test_rp_explain_costs.py::test_plan[a join's sort keys only the order by columns no where fixes], tests/backlog/test_rp_explain_costs.py::test_plan[a single table's sort keys only the order by columns no where fixes])
