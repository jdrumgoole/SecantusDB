### Rust PostgreSQL server: a system catalog's unique indexes prove a join unique

The planner now counts a system catalog's own unique indexes when it asks
whether a join's inner side is unique, as PostgreSQL's
`relation_has_unique_index_for` does. `explain select c.relname from
pg_class c left join pg_namespace n on n.oid = c.relnamespace` is now a
bare `Seq Scan on pg_class c`, as on PostgreSQL 15.20:
`pg_namespace_oid_index` proves `n` unique and nothing reads it, so the
join is removed. Until now only the unique indexes of a user's tables were
consulted, so the join stayed a Hash Left Join.

#### Fixed

- `secantus-pg`: `unique_index_fixed` takes a `pg_catalog` table's unique
  indexes (all immediate, with no predicate and plain columns), so a LEFT
  JOIN to a catalog nothing reads is removed, an `IN` over a catalog's
  unique column is planned as an inner join (`reduce_unique_semijoins`),
  and a join to a catalog is `Inner Unique` where its key fixes one.

Fixes RP-1541 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a catalog nothing reads is removed],
tests/backlog/test_rp_explain_costs.py::test_plan[a left join fixing a catalog's two-column key is removed],
tests/backlog/test_rp_explain_costs.py::test_plan[an in over a catalog unique on its column is an inner join])

Filed RP-2007: EXPLAIN VERBOSE names a system catalog's schema `public`
where PostgreSQL prints `pg_catalog`.
