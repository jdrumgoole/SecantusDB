### Rust PG server: EXPLAIN numbers a set operation's second scan of one table

`explain select a from e union all select a from e` now prints the second
arm as `Seq Scan on e e_1`, as PostgreSQL 15.20 does, where the server
printed `Seq Scan on e` twice.

#### Fixed

- EXPLAIN names the query's own scans in the order PostgreSQL flattens its
  range table (`set_plan_references`, then `select_rtable_names_for_explain`):
  each UNION ALL arm it pulls up first, in arm order, then each subquery it
  plans on its own (a Subquery Scan's body, an arm with a join, a LIMIT, a
  grouping or a sort), so a join arm's `e` beside a later scan arm's is
  `e_1`, and a security barrier view's `k` beside the query's is `k_1`. The
  CTEs' and InitPlans' relations are numbered after them, as before.
- EXPLAIN's structured formats print `"Subplans Removed": 0` on an Append
  (`ExplainMissingMembers`).
- Fixes RP-1749 (`tests/backlog/test_rp_target_initplans.py::test_a_union_alls_second_scan_is_numbered`,
  `tests/backlog/test_rp_found_rp1749.py::test_each_scan_is_named_in_range_table_order`).
- Fixes RP-1590 (`tests/backlog/test_rp_found_rp1313.py::test_a_second_scan_of_a_table_is_numbered`),
  the same defect filed from RP-1313.
- Fixes RP-2086 (`tests/backlog/test_rp_found_rp1749.py::test_a_json_append_counts_its_removed_subplans`).
  Files RP-2087: EXPLAIN draws every set operation as a bare Append of its
  two sides (no HashAggregate for a UNION, no HashSetOp for an INTERSECT or
  EXCEPT, no Sort or Limit over it, a three-arm UNION ALL nested, no
  VERBOSE Output on a scan arm).
