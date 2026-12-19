### EXPLAIN of a FROM-less aggregate reads its Result

`explain select count(*)` drew the Aggregate over a `Subquery Scan on
*one*` over a `Result`, every node priced at zeros: the planner reads a
FROM-less aggregate from a one-row derived table (`over_one_row`), which
PostgreSQL never has. The Aggregate now reads the statement's own `Result`,
which is `select where <the WHERE>`'s: gated by its `One-Time Filter`
(`false`, `NULL::boolean`, or a stable call deparsed) and priced as
`create_result_path` prices it, with no columns. The Aggregate is priced by
`cost_agg`'s AGG_PLAIN over its one row, and under VERBOSE prints its
target list as `Output`. An EXISTS or a scalar subquery of one draws the
same InitPlan.

#### Fixed

- Fixes RP-2140
  (`tests/backlog/test_rp_found_rp303.py::test_a_from_less_aggregate_reads_a_result`).
- Files RP-2142 (a plain aggregate under a LIMIT or an ORDER BY is
  unpriced) and RP-2143 (an aggregate of two arguments, `string_agg`, is
  unpriced); RP-1566 now names the FROM-less HAVING shapes
  (`test_a_from_less_having_is_the_aggregates_filter`).
