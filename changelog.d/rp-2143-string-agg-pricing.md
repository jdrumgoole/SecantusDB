### EXPLAIN prices `string_agg`

`explain select string_agg('a', ',')` printed the Aggregate at zeros:
`agg_clause_costs_of` resolved no `pg_aggregate` row for `string_agg`, whose
separator is its second argument. It now resolves `string_agg(text, text)`,
or `(bytea, bytea)` for a bytea argument, and prices its transition and
final functions as `cost_agg` does; two calls that differ only by
separator are two calls.

#### Fixed

- Fixes RP-2143
  (`tests/backlog/test_rp_found_rp303.py::test_a_two_argument_aggregate_is_priced`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[a plain string_agg is priced]`
  and `test_plan[a plain string_agg is priced under verbose]`).
- Files RP-2146: a GROUP BY over one table prices counts only.
