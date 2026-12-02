### EXPLAIN prices a GROUP BY of an expression, and a key left out of the select list

`secantusd-pg` now prints PostgreSQL 15's estimate for a hashed GROUP BY
whose key is an expression (`group by upper(b)`, `group by a % 3`) over one
table's sequential scan, where it printed every cost as zero.

#### Fixed

- `explain select upper(b), count(*) from e group by upper(b)` printed the
  HashAggregate and its Seq Scan at `cost=0.00..0.00 rows=0 width=0`. The
  scan now computes the key and returns its value (`make_group_input_target`),
  the output prices it once a group, and the groups are counted over the
  columns the key reads, as PostgreSQL 15.20 does.
- A GROUP BY key left out of the select list (`select count(*) from e group
  by b`) was unpriced, with no InitPlan and above one; PostgreSQL prices it
  as a resjunk entry of the aggregate's target list.
- Fixes RP-1310 (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by of an expression is priced]`).
  Fixes RP-1790 (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by of a key left out of the select list is priced]`).
  Files RP-1791: a GROUP BY key projected twice is still unpriced.
