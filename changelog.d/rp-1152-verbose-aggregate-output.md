### EXPLAIN VERBOSE of an aggregate over one table prints every node's `Output`

`secantusd-pg` now prints the target lists PostgreSQL 15.20 prints under
`EXPLAIN (VERBOSE)` for an aggregate over one relation, where it printed
the plain plan.

#### Fixed

- `explain (verbose) select count(*) from e` printed `Aggregate` over
  `Seq Scan on e` with nothing else. Now the Aggregate, HashAggregate or
  GroupAggregate prints its `Output` and its `Group Key` prefixed (`e.b`).
  A Sort or Limit above it prints the same list, with each entry the Agg
  computes in parentheses (`(count(*))`), and its Sort Key prefixed. The
  scan is named schema-qualified (`public.e`) and prints its quals
  prefixed. It returns the table's physical target list (an index-only
  scan returns the index's columns), or, when a grouping key is an
  expression, the keys and then the columns the rest reads
  (`make_group_input_target`). ORDER BY and GROUP BY keys the select list
  lacks are resjunk entries, in PostgreSQL's order.
- `explain (verbose) select a from e x where x.a > 3`, a WHERE qualified by
  the relation's alias, printed as without VERBOSE. Now it prints `Seq
  Scan on public.e x`, `Output: a` and `Filter: (x.a > 3)`.
- Fixes RP-1152 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of an aggregate prints its output]`
  and eleven more aggregate cases). Its remainder, an aggregate over a
  join, stays open with
  `test_plan[explain verbose of an aggregate over a join prints its output]`.
- Fixes RP-1983 (`tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of an aliased relation qualified in its where]`).
