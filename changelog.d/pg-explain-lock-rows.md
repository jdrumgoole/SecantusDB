### EXPLAIN of `SELECT ... FOR UPDATE` draws its LockRows

`secantusd-pg` now plans a locking select's EXPLAIN as PostgreSQL 15 does:
a `LockRows` node over the plan, after its Sort and below its Limit, priced
one `cpu_tuple_cost` a row over its input, every relation's scan carrying
the `ctid` its row mark reads.

#### Fixed

- `EXPLAIN` of a select with `FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`
  or `FOR KEY SHARE` drew the plan without its `LockRows`. It now draws
  one, with the Limit priced over it, the select's InitPlans hung on it
  and charged to it, and each node's width 6 bytes wider per relation for
  its `ctid`. Under VERBOSE, a single relation's lists end with `ctid`.
  A FROM-less select still draws none, as it has no row marks.
- A locking select's scan of an index holding every column it reads was
  drawn and priced as an Index Only Scan. The `ctid` it also reads is in
  no index, so it is now a plain Index Scan, priced as one.
- `EXPLAIN ANALYZE` of a locking select printed no `Rows Removed by
  Filter` on its Seq Scan. Without `SKIP LOCKED` the scan's counts are
  the unlocked scan's, and it now prints them.
- Fixes RP-1748 (`tests/backlog/test_rp_target_initplans.py::test_for_update_is_a_lockrows`).
- Fixes RP-2088 (`tests/backlog/test_rp_lock_rows.py::test_a_locked_scan_counts_the_rows_its_filter_removed`).
- Files RP-2089 (a locked FROM subquery or view is not pulled up), RP-2090
  (a locking join on the general path is unpriced), RP-2091 (VERBOSE lists
  of a locking join), RP-2092 (a non-table relation's whole-row mark) and
  RP-2093 (`EXPLAIN ANALYZE` of a locking select's Sort), with their gap
  tests in `tests/backlog/test_rp_lock_rows.py`, and RP-2094 (an ORDER BY
  a column a WHERE equates with an InitPlan's output), with its gap test in
  `tests/backlog/test_rp_target_initplans.py`.
