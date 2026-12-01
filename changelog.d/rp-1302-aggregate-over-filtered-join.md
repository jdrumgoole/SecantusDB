### Rust PG server: EXPLAIN of an aggregate over a filtered join prints the join

An aggregate over a join whose WHERE runs per row (`length(e.b) > 1`, two
columns compared, a comma join's `e.a = k.a`) printed a `Subquery Scan on`
with no name between the aggregate and its join, and priced neither. That
select is the planner's own, not the query's: the join is now the
aggregate's input, as in PostgreSQL 15. A plain aggregate is priced over
the join path the same rows have under a select, so `select count(*) from
e join k on e.a = k.a where e.a = 3 and length(e.b) > 1` is PostgreSQL's
Aggregate over a Nested Loop into `Index Only Scan using k_pkey`. A
subquery the query names is drawn as before, and execution is unchanged.

#### Fixed

- EXPLAIN of a plain aggregate over a join beside an expression comparison.
  Fixes RP-1302 (tests/backlog/test_rp_explain_costs.py::test_plan[a plain aggregate over a class constant join beside an expression qual])
- EXPLAIN of a GROUP BY over a comma join.
  Fixes RP-1159 (tests/backlog/test_rp_explain_costs.py::test_plan[a group by over a comma join prints the join])

#### Added

- Filed, found while working RP-1302: RP-1565 (joins beside an expression
  comparison still unpriced), RP-1566 (HAVING prints no `Filter`), RP-1567
  (an aggregate over a subquery that joins prints a `Result`), RP-1568 (an
  aggregate over a three-table chain keeps its written order), RP-1569 (an
  aggregate of an expression over a join, or over a join of an index range,
  is unpriced), RP-1570 (an aggregate over one table filtered by an
  expression prints a Subquery Scan).
