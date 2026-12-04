### Rust PG server: EXPLAIN leaves out a filter the index condition implies

An index or bitmap scan's `Filter` no longer prints a clause its index
quals prove, as PostgreSQL's `create_indexscan_plan` and
`create_bitmap_scan_plan` drop one through `predicate_implied_by`:
`explain select a from k where a = 5 and a <> 7` prints `Index Cond:
(a = 5)` alone, on a lone scan and on a nested loop's side.

#### Fixed

- The proof is a port of `predtest.c`'s `operator_predicate_proof` over
  the printed quals: `BT_implic_table` with the two constants compared by
  value within one B-tree operator family (integers, `numeric`, floats,
  and `text` for equality), `BT_implies_table` for the same two operands,
  and an `OR` predicate proved by any arm. A shape it does not know stays
  a filter. The nested loop's parameterized scan uses the same proof
  over its join and own index quals in place of its text match of `<>`.

Fixes RP-1443 (tests/backlog/test_rp_explain_costs.py::test_plan[a filter the index condition implies is not printed], tests/backlog/test_rp_explain_costs.py::test_plan[a nested loop side's filter its index condition implies is not printed])
