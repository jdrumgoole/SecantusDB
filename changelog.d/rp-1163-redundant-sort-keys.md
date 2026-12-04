### A repeated ORDER BY key sorts and prints once on the Rust PostgreSQL server

`secantusd-pg` drops an ORDER BY key an earlier key already sorts by, as
PostgreSQL's planner does for a redundant pathkey. `explain select a, b
from e order by b desc, b` prints `Sort Key: b DESC`, as PostgreSQL 15.20
does, where it printed `Sort Key: b DESC, b`. The rows come back in the
same order.

#### Fixed

- A Sort printed an ORDER BY key once for each time it was written. A key
  over a column an earlier key already sorts by is now left out, whatever
  its direction or NULLS placement: over one table, over a join, under an
  ordinal (`order by b desc, 2, b`), above a HashAggregate, and over
  `generate_series`. So is a computed key equal to an earlier one
  (`order by upper(b), upper(b)`, and an output name with the expression
  it names). PostgreSQL's parser matches such a key to the target entry
  the first one added, a volatile call too, so `order by random(),
  random()` now sorts by one random value, not two.
- Fixes RP-1163 (`tests/backlog/test_rp_explain_costs.py::test_plan[a sort key repeated prints once]`,
  `[a sort key repeated over a join prints once]`,
  `[a sort key repeated above a hash aggregate prints once]`,
  `[a computed sort key repeated prints once]`,
  `[a volatile sort key repeated prints once]`), with the planner's own
  test `secantus-pgplan` `tests::a_repeated_order_by_key_is_dropped`.
  Files RP-1985: a key an inner join's ON equates with an earlier one
  (`order by e.a, k.a`) still prints. Files RP-1986: a key under an
  explicit `COLLATE` prints as its internal field name (`__order0`).
