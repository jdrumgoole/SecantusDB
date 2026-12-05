### Rust PG server: EXPLAIN prices a Sort, a LIMIT or an Aggregate over an expression filter

One table's scan whose WHERE holds an expression comparison (`length(c) >
1`, `b + 1 > 3`) is now priced under a Sort, a LIMIT and a plain
aggregate, as it already was alone. The scan is the path PostgreSQL 15
keeps for that node, each path filtering the rows it fetches by the
expression: `select a from k1000 where a < 20 and length(c) > 1 limit 2`
is `Limit (cost=0.28..3.08 rows=2 width=4)` over `Index Scan using
k1000_pkey`, and an index already in an ORDER BY's order competes with
the Sort. Before, all three printed every cost as zero over a Seq Scan,
and the aggregate printed a Subquery Scan that PostgreSQL merges away.

A table with an index on an expression, or a partial one, still
declines, as either could match the comparison itself.

#### Fixed

- EXPLAIN of a LIMIT, a Sort or an aggregate over an index range beside
  an expression comparison.
  Fixes RP-1551 (tests/backlog/test_rp_explain_costs.py::test_plan[an expression filter beside an index range under a limit])
- EXPLAIN of a plain aggregate over one table filtered by an expression
  printed an unpriced Subquery Scan between the Aggregate and the scan.
  Fixes RP-1570 (tests/backlog/test_rp_explain_costs.py::test_plan[a lone expression filter under an aggregate])
