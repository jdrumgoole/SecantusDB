### The Rust PG server reads a DESC index for min and max

`min(x)` and `max(x)` read an index on `x` whatever its direction and NULLS
ordering, as PostgreSQL 15 does: forwards where the index's first key runs the
way the aggregate wants, backwards otherwise.

#### Fixed

- `min(x)` over `create index ... (x desc)` is an InitPlan reading the index
  backwards, priced as on 15.20, where it was an unpriced Aggregate; `max(x)`
  reads it forwards, and an index `(x desc nulls last)` or `(x nulls first)`
  serves either. Fixes RP-1788
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a min over a desc index reads it backward]`).
