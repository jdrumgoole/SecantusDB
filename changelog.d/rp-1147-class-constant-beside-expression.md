### Rust PG server: a class-constant join beside an expression qual is PostgreSQL's Nested Loop in EXPLAIN

A two-table join whose WHERE fixes the join key to a constant, and also
filters the unindexed side by an expression comparison (`length(e.b) >
1`, `lower(e.b) = 'v3'`), is now the priced Nested Loop PostgreSQL 15
plans: the class's constant on both scans, the side with the expression
its sequential scan running it per row, the other side's index under an
`Index Cond`. It was an unpriced Hash Join with every cost zero. Where
the constant is written on the other side (`where k.a = 3 and length(e.b)
> 1`) the class's generated equality now reaches the expression's side,
ahead of the costlier expression, as `order_qual_clauses` sorts it:
`Filter: ((a = 3) AND (length(b) > 1))`.

#### Fixed

- EXPLAIN of an inner or comma join whose class holds a constant, beside
  expression comparisons on a side with no index.
  Fixes RP-1147 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join beside an expression qual is a nested loop])

#### Added

- Filed, found while working RP-1147: RP-1300 (a class equality printed
  after a costlier IN list), RP-1301 (an expression qual on the indexed
  side), RP-1302 (a plain aggregate over such a join prints a nameless
  Subquery Scan), RP-1303 (EXPLAIN ANALYZE of a class-constant join counts
  no rows below it), RP-1304 (EXPLAIN ANALYZE of a lone filtered Seq Scan
  prints no `Rows Removed by Filter`); RP-1149 gains the LEFT JOIN beside
  an expression qual.
