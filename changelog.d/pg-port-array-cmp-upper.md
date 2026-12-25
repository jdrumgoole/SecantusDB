### A Sort, Limit or Aggregate over an array comparison is planned

`select count(*) from a where t = array[1, 1]`, over an indexed `t int[]`,
was an unpriced Aggregate over a Subquery Scan of a Seq Scan, though the
same WHERE alone was priced. An array comparison runs per row, by
`array_cmp`, which no storage filter expresses. PostgreSQL plans it as any
other column's clause, so a plain EXPLAIN now plans a WHERE that lowers
whole with its array comparisons as filters as that filter. The Aggregate
is PostgreSQL 15.20's, over a Bitmap Heap Scan, and so are the Sort, the
Limit, GROUP BY and DISTINCT above one. The statement still runs as
written, and so does EXPLAIN ANALYZE.

#### Fixed

- A Sort, Limit, Aggregate, HashAggregate or DISTINCT over an array
  column's comparison with a constant is planned and priced as PostgreSQL
  15.20 plans it, where every cost printed zero and an Aggregate read
  through a Subquery Scan. Fixes RP-1815
  (`tests/backlog/test_rp_found_rp1070.py::test_explain_prices_an_aggregate_over_an_array_key`,
  `tests/backlog/test_rp_found_rp1070.py::test_explain_prices_a_sort_over_an_array_key`,
  `tests/backlog/test_rp_array_cmp_upper_nodes.py`).
- `EXPLAIN VERBOSE` of a Bitmap Heap Scan over one Bitmap Index Scan prints
  the scan's `Output`, schema-qualifies its relation and prefixes its
  Recheck Cond and Index Cond, for any column. Under an Aggregate it prints
  the physical target list, or none where the aggregates read no column
  (`count(*)`), as `use_physical_tlist` leaves a bitmap scan's empty target.
