### Rust PG server: EXPLAIN prices a CTE that reads another, and draws a WITH inside a CTE under its plan

A CTE whose body reads a CTE written before it is now planned and priced
as PostgreSQL's `subquery_planner` plans it: the CTE it reads is a CTE
Scan of that CTE's own plan, which the statement pays for once. A WITH
inside a CTE's body is drawn under that CTE's plan, not beside it under
the top node.

#### Fixed

- `explain with c as materialized (select a from k), d as materialized
  (select a from c) select * from d` printed zeros on `CTE Scan on d` and
  on `d`'s plan; it now prints PostgreSQL's `CTE Scan on d
  (cost=35.00..55.00 rows=1000 width=4)` over `CTE Scan on c
  (cost=0.00..20.00 rows=1000 width=4)`, and a chain of three charges each
  plan once.
- `with c as materialized (with d as materialized (select a from k)
  select a from d) select * from c` drew `CTE d` beside `CTE c`; it is now
  an InitPlan of `c`'s plan, `CTE Scan on d  (cost=15.00..35.00 rows=1000
  width=4)`.

Fixes RP-1736 (tests/backlog/test_rp_cte_scan.py::test_a_cte_reading_another_cte_is_priced,
tests/backlog/test_rp_cte_scan.py::test_a_with_inside_a_cte_is_drawn_under_its_plan,
tests/backlog/test_rp_cte_scan.py::test_a_chain_of_ctes_charges_each_plan_once).
Files RP-2052 (a join of CTE Scans with no join clause is unpriced).
