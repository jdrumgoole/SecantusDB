### EXPLAIN of an aggregate over `generate_series` reads its Function Scan

`explain select sum(g) from generate_series(1,3) g` printed the Aggregate
over a `Subquery Scan on g` over `Function Scan on generate_series g_1`,
every node at zeros: the executor reads the series as a FROM subquery under
an aggregate. A plain aggregate over the series now draws the scan
PostgreSQL runs, `Function Scan on generate_series g`, priced by
`cost_functionscan` (with a WHERE that `series_qual` prices, its quals and
selectivity) and as wide as the series' column where an aggregate reads
it, and prices the Aggregate over it as `cost_agg`'s AGG_PLAIN does.

#### Fixed

- Partly fixes RP-2144
  (`tests/backlog/test_rp_found_rp303.py::test_an_aggregate_over_a_series_reads_its_scan`).
  Still open: `unnest`, a grouped aggregate, VERBOSE, and a WHERE the
  series pricing does not model.
