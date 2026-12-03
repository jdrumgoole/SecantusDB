### `enable_sort = off` disables a Sort

On the Rust PostgreSQL server, `set enable_sort = off` now does what it
does in PostgreSQL 15: every Sort it prices adds `disable_cost` (1e10)
to its startup, as `cost_sort` does. That covers a Sort over one table's
rows, under a Limit, a WindowAgg or a GROUP BY, above a join, and the Sort
weighed when choosing a sorted or hashed set operation. `EXPLAIN` prints
`Sort (cost=10000000064.83..10000000067.33 ...)` where it printed
`64.83..67.33`. The plan choice changes too: an index scan already in the
ORDER BY's order now wins over a Sort that was cheaper with the setting
on (`select * from k where b = 'v1' order by a` reads `k_pkey`). The
Sorts the join search prices for a merge join's inputs still ignore the
setting, so a join ordered by its own key is printed unpriced under it
(RP-1315 stays open for that part).

#### Fixed

- `secantus-pg` (`scan_estimate.rs` `SortGucs`, `PgHandler::sort_gucs` /
  `join_sort_cost`) / `secantus-pgplan` (`joincost::cost_sort_disabled`):
  a Sort under `enable_sort = off` carries `disable_cost`.

Fixes RP-1315 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a sort under enable sort off carries the disable cost])

Filed RP-1847: a window ordered by a primary-key column prints `Sort Key:
_id`, and is never read through its index.
