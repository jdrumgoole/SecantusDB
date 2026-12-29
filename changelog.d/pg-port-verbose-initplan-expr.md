### A select list's expression over a subquery is drawn, and a constant decides first

`EXPLAIN VERBOSE select 1 + (select 2)` printed `Output: NULL::integer`:
the PostgreSQL server folded the select list through the NULL that stood
for the subquery's value. It now prints `Output: (1 + $0)`, the expression
over the InitPlan's Param, as PostgreSQL does.

PostgreSQL simplifies an AND or an OR whose arm is a constant before it
plans the statement's subqueries, so an arm the constant decides goes with
its subqueries, which are never planned or run. `select (select 1/0) > 0
and false` answers `false`, where this server raised `division by zero`,
and `(select true) and true` is drawn as `$0`, `(select true) and false` as
`false` with no InitPlan. A select list, a WHERE, a HAVING and a JOIN's ON
are simplified this way when they hold a subquery.

#### Fixed

- Fixes RP-2136 (`tests/backlog/test_rp_found_rp303.py::test_a_select_list_initplan_is_drawn_verbose`,
  `tests/backlog/test_rp_verbose_initplan_expressions.py`).
