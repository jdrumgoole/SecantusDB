### Rust PG server: EXPLAIN prices a CTE Scan under a Filter, a Sort or an Aggregate

`secantusd-pg` prints PostgreSQL 15.20's estimates for a `CTE Scan` with a
WHERE, for a Sort of the columns it returns, and for a plain Aggregate
over one, where it printed zeros.

#### Fixed

- `explain with c as materialized (select a from k) select * from c where
  a = 1` printed `CTE Scan on c  (cost=0.00..0.00 rows=0 width=0)`; it
  prints PostgreSQL's `(cost=15.00..37.50 rows=5 width=4)`. The scan pays
  `cost_ctescan`'s operators a tuple for its quals, and keeps the rows
  their selectivity gives with no statistics, as a CTE's outputs have
  none: an equality one over the CTE's rows up to 200 distinct values,
  an inequality a third, a range on one column 0.005.
- A Sort over a CTE Scan of the columns it returns, and an ungrouped
  Aggregate of plain columns over one (`count(*)`, `sum(a)`, `max(b)`),
  printed zeros on both nodes; they are priced from the scan's estimate,
  the scan as wide as what the node above reads.
- A computed select-list entry over a CTE Scan is evaluated once an
  output row: `select a + 1 from c` printed `cost=15.00..35.00` for
  PostgreSQL's `15.00..37.50`.
- Fixes RP-1735 (`tests/backlog/test_rp_cte_scan.py::test_a_cte_scan_under_a_filter_or_an_aggregate_is_priced`).
  Files RP-2050: an ORDER BY key a WHERE constant fixes still sorts a CTE
  Scan, and RP-2051: such a Sort prints a computed output's key as the
  column it reads.
