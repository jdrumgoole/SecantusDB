### EXPLAIN ANALYZE counts below a Hash Join with a Join Filter

`secantusd-pg` now prints the counts below a Hash Join whose ON has a
conjunct beside its hash clause, as PostgreSQL 15 counts them: each scan's
actual rows, the Hash node's `Buckets / Batches / Memory Usage` line, and
the join's `Rows Removed by Join Filter`.

#### Fixed

- `explain (analyze) select e.b from e join k on e.a = k.a - 1 and k.b > e.b`
  printed the Hash Join's own actual rows and nothing below it. The Join
  Filter now runs on each pair the hash clause matches, as
  `ExecHashJoinImpl` runs its `joinqual`, for an inner, LEFT, RIGHT, FULL or
  anti join of two Seq Scans. A RIGHT or FULL join marks a hashed row as
  matched only where the filter held. An anti join stops an outer row at
  the first pair the filter keeps, scanning the bucket newest first because
  `ExecHashTableInsert` pushes each tuple onto the bucket's head.
  Fixes RP-390 in part
  (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a hash join beside an on inequality counts the rows it removes]),
  with regression tests for anti, LEFT, RIGHT and FULL joins over repeated
  and NULL keys in the same file.
- Filed RP-2114: an ON's OR with an equality arm across both tables is
  unpriced, and beside an expression key it is not a hash join.
