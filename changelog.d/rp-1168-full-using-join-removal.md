### Rust PG server: a FULL USING join reduced to a LEFT join nothing reads is removed

A FULL JOIN written with `USING` that the WHERE reduces to a LEFT (or
RIGHT) join is now removed when the query never reads its inner side, as
PostgreSQL 15.20 removes it: `select e.b from e full join k using (a)
where e.a > 0`, with `k.a` unique, is a bare `Seq Scan on e`. A query that
reads the merged column keeps the join, since that column is
`COALESCE(e.a, k.a)` and so reads `k`.

#### Fixed

- `reduce_outer_joins`' kinds now reduce a USING join as any other, and
  join removal takes a FULL USING join's merged column as reading both
  sides whatever kind the join is reduced to.

Fixes RP-1168 (tests/backlog/test_rp_explain_costs.py::test_plan[a full using join a where reduces to a removable left join is removed])
