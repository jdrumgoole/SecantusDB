### Rust PG server: a join over a CTE Scan returns its rows in its plan's order

A join with a `CTE Scan` for a side read its left side first, whatever
plan EXPLAIN drew for it, so the rows came back in the CTE's own order:
`with c as materialized (select a, b from k order by b, a) select x.a
from c x, c y where x.a = y.a` returned 10, 20, 30, ... where
PostgreSQL's `Merge Join` returns 1, 2, 3, .... The executor now runs the
join EXPLAIN prices, from the same estimate: a merge join returns its
rows in key order, a hash join in its outer side's order (the right side
when the left one is hashed), and a LEFT join that hashes its preserved
side is a hash right join. This holds for a comma join's WHERE equality and an
ON, and for two CTEs or a CTE and a table. Outside EXPLAIN, each CTE's body
is planned once a run to find the rows its scan reads.

EXPLAIN also attaches a statement's CTE InitPlans in its WITH order, as
PostgreSQL does, where it drew them in the order the plan's sides first
read them.

#### Fixed

- A join with a CTE Scan for a side returns its rows in the order of the
  plan PostgreSQL runs for it.
  Fixes RP-1738 (tests/backlog/test_rp_cte_scan.py::test_a_merge_join_of_cte_scans_returns_rows_in_key_order, tests/backlog/test_rp_cte_scan.py::test_a_join_of_cte_scans_returns_its_plans_rows)
- EXPLAIN draws `CTE c` before `CTE d` in a query that defines them in
  that order, though its join reads `d` first.
  Fixes RP-2058 (tests/backlog/test_rp_cte_scan.py::test_cte_initplans_are_drawn_in_with_order)

#### Known gaps

- A join of a CTE Scan and an analysed table is still unpriced, and runs
  in its written order (RP-2056). So is a join with a filtered CTE Scan
  for a side (RP-2057).
