### Rust PG server: a constant beside an aggregate is part of the aggregate's plan

`explain select count(*), 1 from e` now prints the `Aggregate` as the top
node, and `select 1 from e group by a` the `HashAggregate` with its
`Group Key`, as PostgreSQL does. A constant in a grouped select list is
computed per output row in the aggregate's own target list, where it
used to be split into a FROM subquery that EXPLAIN drew as `Subquery Scan
on __grp`, a node no PostgreSQL plan holds.

#### Fixed

- A select-list entry that reads no column (`1`, `'x'`, `null`,
  `current_date`) beside an aggregate or a GROUP BY no longer sends the
  statement through the grouped-subquery rewrite; its rows, column names
  and types are unchanged.
- Fixes RP-1745 (`tests/backlog/test_rp_target_initplans.py::test_a_constant_beside_an_aggregate`,
  `test_a_constant_beside_an_aggregate_answers`).
  Files RP-2065 to RP-2069 (`tests/backlog/test_rp_found_rp1745.py`): an
  aggregate with a computed target entry is unpriced; an ordered grouping
  that computes or aggregates nothing is drawn as the wrong node; an ORDER
  BY of a constant beside an aggregate draws a Sort over `__agg`; a
  DISTINCT over a grouping draws `__don` or no node; a ROLLUP is a
  HashAggregate where PostgreSQL draws a MixedAggregate.
