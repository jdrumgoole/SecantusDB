### Rust PG server: EXPLAIN puts a class's equality where its cost sorts it

Where a join's WHERE fixes the join key to a constant, PostgreSQL also
filters the other table by it, and `order_qual_clauses` sorts that
generated equality among the scan's own conditions by cost. EXPLAIN
placed it before an expression comparison only, so it printed after an
`IN` list of three or more, an `OR` or a negated `AND`. Each condition
now carries its `cost_qual_eval` cost, and the equality goes before the
first one costing more than its one operator: `Filter: ((a = 3) AND (b =
ANY ('{v1,v3,v5}'::text[])))`. An `IN` list of two costs the same, so the
equality stays after it.

The conditions of a printed `Filter` were also split at every ` AND `.
Beside an `OR` holding an `AND` the equality was printed inside the `OR`,
a different condition; beside a string holding ` AND `, or a boolean
column on its own, it was not printed. Only EXPLAIN's text was wrong, not
the rows returned.

#### Fixed

- EXPLAIN's order of a join class's generated equality among a scan's
  costlier conditions.
  Fixes RP-1300 (tests/backlog/test_rp_explain_costs.py::test_plan[a class equality goes before a costlier IN list])
- EXPLAIN of that equality beside an `AND` inside an `OR` or a string, or
  a boolean column.
  Fixes RP-1547 (tests/backlog/test_rp_explain_costs.py::test_plan[a class equality beside an AND inside an OR])

#### Added

- Filed, found while working RP-1300: RP-1548 (a LEFT JOIN's generated
  equality after its ON's constant), RP-1549 (a LEFT JOIN with a fixed
  outer key beside an expression on its nullable side), RP-1550 (a
  class-constant join beside a `NOT` of a boolean column).
