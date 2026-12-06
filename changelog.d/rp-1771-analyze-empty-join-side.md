### EXPLAIN ANALYZE counts a join stopped early by an empty side

On the Rust PostgreSQL server, `EXPLAIN ANALYZE` of a hash join or a
nested loop with an empty side now prints the counts PostgreSQL 15.20
prints, where it used to print bare nodes below the join.

#### Fixed

- A hash join whose hash table is empty stops after reading the outer
  side's first row, as `ExecHashJoinImpl` does when the outer plan's
  startup cost is below the Hash's total: the outer scan prints `actual
  rows=1` (with the rows its Filter removed before that one), and the Hash
  its empty table's `Buckets: 1024  Batches: 1  Memory Usage: 8kB`.
- A hash join whose outer side returns no rows prints the Hash and its scan
  `(never executed)`: the outer row was read before the hash was built.
- A LEFT or anti hash join over an empty hash table reads every outer row
  and is counted as PostgreSQL counts it.
- A nested loop over an empty outer side prints its inner index scan
  `(never executed)` (found while working RP-1771).
- Fixes RP-1771 (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a join whose hashed side is empty reads one outer row]`,
  and the scenarios beside it for a filtered outer side, a LEFT join, an
  anti join and an empty outer side).
- Fixes RP-2106 (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a nested loop over an empty outer side never runs its probe]`,
  `test_plan[analyze of a left join's nested loop over an empty outer side never runs its probe]`).
  Files RP-2107 (EXPLAIN ANALYZE of a correlated NOT EXISTS), RP-2108 (a
  class with two unequal constants under ANALYZE) and RP-2109 (ANALYZE
  counts below joins whose scans' filters are not found).
