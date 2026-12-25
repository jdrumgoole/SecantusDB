### An aggregate over a FROM function is priced, and a bigint series answers in bigint

A `generate_series` over `bigint` arguments returned its values as
`integer`. Past the `int4` range they wrapped (`generate_series(3000000000,
...)` read `-1294967296`), so a sum, a GROUP BY or a filter over such a
series answered wrongly, and `pg_typeof` of its column read `integer`. The
PostgreSQL server now returns them as `bigint`, typed so in every select,
subquery and aggregate over the series.

`EXPLAIN` of an aggregate over a FROM function is now planned as
PostgreSQL plans it. A plain aggregate over `unnest` (or any built-in
answered at plan time) is priced over its Function Scan, which returns a
column only where an aggregate reads it. A GROUP BY over `generate_series`
reads the Function Scan itself, which computes an expression key, choosing
a HashAggregate or a GroupAggregate over a Sort as PostgreSQL weighs them,
its groups estimated with no statistics. An aggregate over a series whose
WHERE the series does not take reads the filtered scan rather than two
Subquery Scans.

#### Fixed

- Fixes RP-2144 (`tests/backlog/test_rp_found_rp303.py::test_an_aggregate_over_a_function_reads_its_scan`,
  `tests/backlog/test_rp_function_aggregate.py`).
