### An anti join of a few rows probes the primary key, as PostgreSQL plans it

`EXPLAIN` of a LEFT join that keeps only its NULL-extended rows (`... left
join k on k.a = e.a where k.a is null and e.a < 5`) printed an unpriced
Hash Anti Join when the preserved side has few rows and the other side's
key is its primary key. The Rust PostgreSQL server now draws PostgreSQL
15's plan, a priced `Nested Loop Anti Join` that looks each outer row up in
the index. It changes to the hash join at the same row count PostgreSQL
does.

#### Fixed

- The cheapest of the anti join's nested loops and its hash join is now
  chosen by PostgreSQL's own rules (`add_path`, `set_cheapest`). The lookup
  is drawn as an `Index Scan` with its `Index Cond`, over a plain key or an
  expression (`k.a = e.a - 1`), and as an `Index Only Scan` where the query
  reads only the key. `EXPLAIN ANALYZE` counts each lookup, which stops at
  its first match. The cost of evaluating the expression is added where
  PostgreSQL adds it, for inner joins too, which can change the last digit
  printed.
  Fixes RP-1295 (`tests/backlog/test_rp_explain_costs.py::test_plan[an anti join probing a primary key is a nested loop over its index]`,
  `test_plan[an anti join probing a primary key on an expression is a nested loop over its index]`).
- An anti join over a small table, where a plain nested loop is the
  cheapest plan, was unpriced.
  Fixes RP-1461 (`tests/backlog/test_rp_explain_costs.py::test_plan[an anti join over a small table is a nested loop]`).
- An anti join whose nullable side is much the longer, with a primary key,
  was unpriced. It was compared with a merge join that PostgreSQL never
  considers: one reading that key's index while the other side is unsorted.
  Fixes RP-1462 (`tests/backlog/test_rp_explain_costs.py::test_plan[an anti join against a long primary key is a hash anti join]`).
- `EXPLAIN (VERBOSE)` and the structured formats said `Inner Unique: true`
  for an anti join over a unique key. PostgreSQL never proves that for an
  anti join.
  Fixes RP-1463 (`tests/backlog/test_rp_explain_join_json.py::test_an_anti_joins_inner_side_is_never_proven_unique`).
- `EXPLAIN ANALYZE` printed no counts below an anti join whose preserved
  side is filtered, including a Hash Anti Join.
  Fixes RP-1464 (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of an anti join with a filtered outer side]`).
