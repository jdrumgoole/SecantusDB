### Joins over an analysed table return their rows in their plan's order

A narrow join of two tables on one equality (`select n.b, n2.b from n join
n n2 on n.a = n2.a`) over an analysed table now runs as the plan EXPLAIN's
estimator picks: a hash join hashing either side, its matches newest
first as PostgreSQL's hash buckets return them, or a merge join with
either side outer. Only a LEFT join's Hash or Merge Right Join was applied
before (RP-1617); an inner join came out in the written order. An
aggregate over a join planned as joined rows whose plan hashes the left
side (`string_agg(...)`, `array_agg(...)` beside a further ON clause) now
reads the right side's rows probing the left's, as PostgreSQL's Hash Join
does; only a plan hashing the right side was applied before (RP-1598).
A narrow join hashing its right side, the side as written, still streams
in bounded memory, its held rows newest first; one whose plan swaps or
sorts its sides is read whole, as before (RP-028).

#### Fixed

- Partly fixes RP-2027
  (`tests/backlog/test_rp_explain_costs.py::test_plan[rows of an analysed narrow inner hash join follow its plan]`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate over an analysed hash join hashing its left side reads its plan's rows]`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate over an analysed hash join with a join filter reads its plan's rows]`).
  Still open: a join under a computed select list, which EXPLAIN does not
  price, keeps its written order.
