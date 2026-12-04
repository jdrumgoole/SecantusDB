### Rust PG server: an anti join under an Aggregate or a LIMIT is an anti join

A LEFT join whose WHERE keeps only its NULL-extended rows is now drawn
and priced as the anti join PostgreSQL makes of it when an Aggregate or a
LIMIT sits above it. `explain select count(*) from e left join k on k.a
= e.a where k.a is null and e.a < 5` is `Aggregate (cost=42.71..42.72
rows=1 width=8)` over `Nested Loop Anti Join` and an `Index Only Scan
using k_pkey`. Before, it printed an unpriced `Hash Left Join` with
`Filter: (k.a IS NULL)`, and did the same under `limit 1`.

#### Fixed

- The join under a plain Aggregate is renamed to the anti join, as a
  top-level select's already was. Its `IS NULL` is gone with it, and the
  Aggregate prices it.
- Under a LIMIT with no ORDER BY, the anti join's paths are weighed for
  the LIMIT's share of its rows, as `get_cheapest_fractional_path` weighs
  them. `add_path` keeps paths for their startup cost there too. With
  `limit 2` the loop over a materialised inner wins, where the whole
  result takes the Hash Anti Join. A preserved side whose key's B-tree
  presorts it is not priced under a LIMIT, because a merge over that
  index could start at once and that path is not weighed.

Still open: EXPLAIN ANALYZE of a two-table join under a LIMIT still
draws the hash join the executor runs and counts nothing below the Limit
(filed as RP-2000). The anti join under an Aggregate is drawn under
ANALYZE now but is not counted, which is RP-1675's case; RP-1675 now
verifies it too.

Fixes RP-1466 (tests/backlog/test_rp_explain_costs.py::test_plan[an anti join under an aggregate is an anti join], tests/backlog/test_rp_explain_costs.py::test_plan[an anti join under a limit is an anti join])
