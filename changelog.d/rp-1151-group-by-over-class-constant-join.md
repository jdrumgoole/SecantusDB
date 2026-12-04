### Rust PG server: EXPLAIN of a GROUP BY over a join a WHERE constant fixes

A GROUP BY of bare columns over a join whose key a WHERE constant fixes
(`select count(*) from e join k on e.a = k.a where e.a = 3 group by e.b`)
was drawn as an unpriced HashAggregate over a Hash Join. EXPLAIN now plans
it as PostgreSQL does: the join is the Nested Loop of the two filtered
scans, and the HashAggregate over it is weighed against a GroupAggregate
over a Sort of it, priced with `cost_agg` and `cost_sort`. A key the
constant fixes is left out of the Sort, and with every key fixed the
GroupAggregate is straight over the join. Execution is unchanged.

#### Fixed

- EXPLAIN of a GROUP BY over a class-constant join draws and prices the
  grouping PostgreSQL 15 keeps.
- A GroupAggregate's total is summed in `cost_agg`'s order, so its last
  printed digit matches PostgreSQL's (`25.84`, not `25.83`).

Fixes RP-1151 (tests/backlog/test_rp_explain_costs.py::test_plan[a group by over a join a constant fixes is a sorted group aggregate])

#### Filed

- RP-1982: a GROUP BY over a join with no constant fixing its key (a
  parameterized Nested Loop), or over a further join key, is still an
  unpriced HashAggregate.
