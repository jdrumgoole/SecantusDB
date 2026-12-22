### EXPLAIN shows `x = x` as `x IS NOT NULL`

The Rust PostgreSQL server now plans a WHERE conjunct that compares a
column with itself as PostgreSQL's `process_equivalence` does: a strict,
mergejoinable `=` becomes a null test, once each time it is written.

#### Fixed

- `explain (costs off) select 1 from e where a = a` prints
  `Filter: (a IS NOT NULL)`, as PostgreSQL 15.20 does, not `Filter: (a = a)`.
  Types whose `=` does not merge (`box`, `xid`, ...) keep the equality.

Fixes RP-1632 (tests/backlog/test_rp_explain_costs.py::test_plan[a column equal to itself is not null])
