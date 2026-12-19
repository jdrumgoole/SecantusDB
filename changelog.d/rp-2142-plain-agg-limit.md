### EXPLAIN prices a plain aggregate under a LIMIT or an OFFSET

`explain select count(*) from n limit 1` printed every node at zeros: the
pricing of a plain Aggregate reads it only at the top of the plan. A plain
aggregate returns one row, so it is now drawn and priced as without its
LIMIT and OFFSET, under a `Limit` that `adjust_limit_rows_costs` prices
over it: an OFFSET moves the startup by its share of the run cost, a count
(a LIMIT 0 counts as one, as `preprocess_limit` makes it) ends the total
at its share, and the rows clamp to one. Under VERBOSE the Limit's
`Output` reads the Aggregate's, each entry but a constant in parentheses.

#### Fixed

- Partly fixes RP-2142
  (`tests/backlog/test_rp_found_rp303.py::test_a_plain_aggregate_under_a_limit_is_priced`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[a plain aggregate's limit is priced as its one row]`
  and five more `RP-2142:fixed` scenarios). Still open: a plain aggregate
  under an ORDER BY.
- Files RP-2144 (an aggregate over a FROM function, `generate_series` or
  `unnest`, is unpriced) and RP-2145 (under VERBOSE a plain aggregate other
  than `count` is unpriced).
