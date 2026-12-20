### EXPLAIN prices `string_agg`, and any aggregate under a GROUP BY over one table

`explain select string_agg('a', ',')` printed the Aggregate at zeros:
`agg_clause_costs_of` resolved no `pg_aggregate` row for `string_agg`, whose
separator is its second argument. It now resolves `string_agg(text, text)`,
or `(bytea, bytea)` for a bytea argument, and prices its transition and
final functions as `cost_agg` does; two calls that differ only by
separator are two calls.

A GROUP BY over one table priced counts only: a grouped `sum`, `max`,
`avg` or `string_agg` left the HashAggregate and its scan at zeros. Its
pricing (RP-322) now reads `get_agg_clause_costs` for every aggregate over
a bare column: each distinct call's transition function a row, its final
function a group, and its result type's width; a repeated call shares one
state, as `find_compatible_agg` makes it.

#### Fixed

- Fixes RP-2143
  (`tests/backlog/test_rp_found_rp303.py::test_a_two_argument_aggregate_is_priced`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[a plain string_agg is priced]`
  and `test_plan[a plain string_agg is priced under verbose]`).
- Fixes RP-2146
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a grouped sum is priced]`,
  `test_plan[a grouped max is priced]`,
  `test_plan[a grouped string_agg is priced]` and four more
  `RP-2146:fixed` scenarios).
- Files RP-2147: a GROUP BY of a table's primary key prints every other
  column the query names in its Group Key.
