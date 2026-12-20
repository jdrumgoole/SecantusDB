### EXPLAIN prices a plain `sum` or `avg`, and a plain `min` or `max` under VERBOSE

`explain select sum(a) from n` printed the Aggregate and its scan at zeros,
as did any plain aggregate other than `count`, `min` and `max`, and under
VERBOSE a plain `min` or `max` too. The plain Aggregate is now priced as
`cost_agg` (AGG_PLAIN) prices it over the cheapest scan, with or without
VERBOSE. A `min` or `max` an index returns first keeps its InitPlan form
without VERBOSE; under VERBOSE that form is not drawn yet.

#### Fixed

- Partly fixes RP-2145
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a plain max is priced under verbose]`,
  `test_plan[a plain sum is priced]`,
  `test_plan[a plain avg beside a count is priced under verbose]` and
  `test_plan[a filtered plain sum is priced]`). Still open: VERBOSE of a
  `min` or `max` an index returns first.
- RP-2134's `count(*)` over a FROM-less subquery, an `Aggregate` over its
  `Result` since RP-2140, moves to a regression test
  (`tests/backlog/test_rp_found_rp303.py::test_a_from_less_subquery_under_an_aggregate_is_pulled_up`);
  the item's other shapes stay open.
