### Rust PostgreSQL server: EXPLAIN reads a partial index the WHERE implies, and no other

`EXPLAIN` on `secantusd-pg` now plans a partial B-tree index as
PostgreSQL's `check_index_predicates` does. A scan whose WHERE implies the
index's predicate reads it as an Index Scan, Index Only Scan or Bitmap Heap
Scan, priced from the index's own size and the predicate's selectivity. The
clauses the predicate covers are neither its index quals nor its `Filter`,
and a bitmap heap scan rechecks the predicate after its index quals. A
partial index whose predicate the WHERE does not imply is no path at all:
before this, every partial index was priced as a full one, so `where a = 5`
printed an Index Scan through an index that cannot hold the row.

#### Fixed

- `explain select * from p where b = 'v1'`, with `p_part` on `p (a) where
  b = 'v1'`, is `Index Scan using p_part on p (cost=0.14..13.64 rows=100
  width=7)` with no Filter, as in PostgreSQL 15.20, and so is the hashed
  side of a join under the same WHERE. A predicate is proved where each of
  its conjuncts is one of the WHERE's, and an `IS NOT NULL` from a strict
  clause on its column. A predicate an equality refutes (`b = 'v2'`, or an
  `OR` with such an arm) leaves the index out. A proof through an operator
  is left unpriced (RP-1949), as is a join side keyed by a partial index
  (RP-1950).
- A partial index is no longer listed as a full index when pricing scans,
  joins and column ranges (`get_actual_variable_range` reads none either).

Fixes RP-1412 (tests/backlog/test_rp_explain_costs.py::test_plan[a scan implying a partial index's predicate], tests/backlog/test_rp_explain_costs.py::test_plan[a join side implying a partial index's predicate])
Fixes RP-1948 (tests/backlog/test_rp_explain_costs.py::test_plan[a scan not implying a partial index's predicate is no path of it])
