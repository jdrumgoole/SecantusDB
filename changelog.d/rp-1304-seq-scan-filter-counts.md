### EXPLAIN ANALYZE counts the rows a lone Seq Scan's Filter removed, and a Seq Scan's rows under a Limit

`secantusd-pg` prints `Rows Removed by Filter` under a filtered Seq Scan
with no node above it, and under a Limit prints the Seq Scan's own
`actual rows` and its `Rows Removed by Filter`, as PostgreSQL 15.20 does.

#### Fixed

- `explain (analyze) select e.b from e where e.a = 3` over a 1000-row
  table printed the Seq Scan and its Filter and nothing more; it now prints
  `Rows Removed by Filter: 999` beneath them, in the structured formats
  too, and with VERBOSE or an expression Filter.
- A Seq Scan under a Limit printed no counts at all. It now prints the rows
  the Limit pulled (its offset and count, or to the end) and those its
  Filter removed before them in scan order, and `(never executed)` under a
  `LIMIT 0`. A Filter that calls a volatile function is still left
  uncounted (RP-1778).

Fixes RP-1304 (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a lone filtered seq scan])
Fixes RP-1776 (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a filtered seq scan under a limit])
