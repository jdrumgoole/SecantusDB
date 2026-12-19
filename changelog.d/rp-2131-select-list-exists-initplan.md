### EXPLAIN draws a select list's EXISTS as an InitPlan

`explain select exists (select 1 from n where a = 3)` answered 0A000
`SubLink is not supported yet`. It now draws the InitPlan PostgreSQL
makes: the subquery as `simplify_EXISTS_query` leaves it, its target list,
ORDER BY, DISTINCT and constant LIMIT dropped (`width=0`), with the
statement's `Result` charged for the subquery's first row alone, as
`cost_subplan` charges an EXISTS. `NOT EXISTS` reads the same parameter.
Under VERBOSE a node with an empty target list no longer prints an empty
`Output:` line, which `show_plan_tlist` never prints.

#### Fixed

- Partly fixes RP-2131
  (`tests/backlog/test_rp_found_rp303.py::test_a_select_list_exists_is_an_initplan`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[a select list's exists is an initplan charged for one row]`).
  Still open: a sublink in a FROM-less WHERE or in a function scan's qual,
  and an EXISTS whose subquery is kept whole (an aggregate, GROUP BY, LIMIT
  0) or under ANALYZE.
- Fixes RP-2135, found while working RP-2131
  (`tests/backlog/test_rp_found_rp303.py::test_an_empty_target_list_prints_no_output`).
- Files RP-2136: under VERBOSE an expression over a select list's InitPlan
  parameter prints its folded NULL (`NULL::integer`) where PostgreSQL
  prints `(1 + $0)`.
