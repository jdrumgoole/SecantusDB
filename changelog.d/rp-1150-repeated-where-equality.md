### Rust PG server: a WHERE equality written twice beside a join is costed once, as PostgreSQL does

On the two-table join path, a WHERE that repeats a `col = const`
(`where e.a = 3 and e.a = 3`) charged the scan for both copies and, on
a column outside the join key, applied the selectivity twice. PostgreSQL
puts both copies into the same equivalence class (`process_equivalence`
finds the class already holds them) and gives the scan one qual. The
repeat is now folded before the sides are priced. A repeated range
(`a > 3 and a > 3`) still counts twice, since no class takes it.

#### Fixed

- `explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 and
  e.a = 3`, inner or LEFT, prices the scan of `e` at PostgreSQL 15.20's
  `17.50` under a `25.80` Nested Loop, not `20.00` under `28.30`.
- `... where e.b = 'v3' and e.b = 'v3'` estimates PostgreSQL's 100 rows of
  `e`, not 10.

Fixes RP-1150 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant written twice is costed once])

Filed RP-1314: an ON equality written twice is still two hash clauses.
