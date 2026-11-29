### Rust PG server: a RIGHT JOIN to a unique key nothing reads is removed

`EXPLAIN` of a RIGHT JOIN onto a unique key nothing reads, written or
reduced from a FULL JOIN by the WHERE, now plans its kept side alone, as
PostgreSQL 15 does: `reduce_outer_joins_pass2` flips a RIGHT join into the
LEFT join of its sides swapped, which `remove_useless_joins` then removes.

#### Fixed

- `explain (costs off) select e.b from k right join e on e.a = k.a`, with
  `k.a` the primary key, printed a `Hash Left Join` of `e` over `k`; it is
  now `Seq Scan on e`. `... from k full join e on e.a = k.a where e.a > 0`
  is now `Seq Scan on e` with `Filter: (a > 0)`. A RIGHT USING join whose
  merged column the query reads is removed too (that column is the kept
  side's), and so is a RIGHT join nested under another join. Join removal
  now takes a RIGHT join's inner side as `larg` and keeps `rarg`.
- Fixes RP-1166 (`tests/backlog/test_rp_explain_costs.py::test_plan[a right join to a key nothing reads is removed]`,
  `[a full join a where reduces to a removable right join is removed]`,
  `[a right using join reading its merged column is removed]`,
  `[a right join nested in a right join is removed]`).
