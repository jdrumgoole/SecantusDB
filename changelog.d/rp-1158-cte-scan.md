### Rust PG server: a CTE PostgreSQL does not inline runs once and is a CTE Scan

Every CTE was inlined into each place that read it, so a CTE read twice, or
written `MATERIALIZED`, ran its body once per reference. The rows were the
same unless the body was volatile: `with c as (select random() r) select
x.r = y.r from c x, c y` answered `false` where PostgreSQL answers `true`.
A CTE that `inline_cte` would not inline (MATERIALIZED, read more than once
and not NOT MATERIALIZED, or calling a volatile function) now runs once per
execution, and every reference reads the rows it made, from the FROM list
and from scalar subqueries alike. A prepared statement runs it again on
each execution, and a CTE inside a correlated subquery runs again for each
outer row. EXPLAIN draws it as PostgreSQL does: the InitPlan `CTE c` on the
top node, and `CTE Scan on c` (or `CTE Scan on c x`) at each reference,
with its WHERE as the scan's `Filter` and a join's `Hash Cond` over it.

#### Fixed

- A volatile CTE read more than once gives every reference the same rows.
- EXPLAIN of a CTE PostgreSQL does not inline: `CTE c` and `CTE Scan`, not
  a `Subquery Scan` over the body (or, read twice, two scans of its table).
  Fixes RP-1158 (tests/backlog/test_rp_explain_costs.py::test_plan[a materialized cte is a cte scan], tests/backlog/test_rp_cte_scan.py::test_a_cte_read_twice_runs_once)

#### Known gaps

- A CTE Scan prints zero costs, and a join of two is not the Merge Join
  PostgreSQL picks (RP-1330). A Sort Key over one is unqualified, and an
  outer join's ON conjunct over the CTE alone is not its scan's Filter
  (RP-1331). EXPLAIN of a select-list scalar subquery leaves out its
  InitPlan (RP-1332).
