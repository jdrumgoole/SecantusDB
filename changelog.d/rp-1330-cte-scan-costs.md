### Rust PG server: EXPLAIN prices a CTE Scan and picks the join over one by its cost

A CTE PostgreSQL does not inline printed zero costs on its `CTE Scan` and
on its own plan, and a join over one was drawn as written, a `Hash Join`
that for a comma join had no condition. EXPLAIN now plans the CTE's body
as the statement it is, so `CTE c` shows its real path, quals and costs
(an `Index Scan` with its `Index Cond`, where it printed a bare `Seq
Scan`); prices each `CTE Scan` from that plan's rows as `cost_ctescan`
does, its width the type averages of the columns read; and adds each CTE
plan's total cost to the top node, as `SS_charge_for_initplans` does. A
join on one equality with a CTE Scan for a side weighs the same hash,
merge and nested loop paths a join of two tables does, the CTE's key
without statistics: `with c as (select a from k) select * from c x, c y
where x.a = y.a` is PostgreSQL's `Merge Join  (cost=154.66..234.66
rows=5000 width=8)` with its `Merge Cond` over a Sort of each scan, and a
LEFT join of a table to a larger CTE is the `Hash Right Join` hashing the
table.

#### Fixed

- EXPLAIN of a CTE PostgreSQL does not inline prints the costs of its plan,
  of a select that is its scan, and of a join over it, and draws the join
  PostgreSQL picks.
  Fixes RP-1330 (tests/backlog/test_rp_cte_scan.py::test_a_cte_scan_is_priced, tests/backlog/test_rp_cte_scan.py::test_a_join_of_two_cte_scans_is_a_merge_join, tests/backlog/test_rp_cte_scan.py::test_a_join_over_a_cte_scan_is_priced)
- EXPLAIN of a materialized CTE prints the Filter of the scan inside it,
  `Filter: (b >= 1900)` below the CTE's `Seq Scan`, as PostgreSQL does.
  Fixes RP-1592 (tests/backlog/test_rp_found_rp1313.py::test_a_materialized_ctes_scan_prints_its_filter)

#### Known gaps

- A CTE Scan under a Filter, a Sort or an Aggregate is still unpriced
  (RP-1735), as is a CTE that reads another CTE (RP-1736). A CTE's
  relation is not numbered after the query's own of the same name
  (RP-1737). A join of CTE Scans returns its rows in the scan's order where
  PostgreSQL's merge join returns them in key order (RP-1738).
