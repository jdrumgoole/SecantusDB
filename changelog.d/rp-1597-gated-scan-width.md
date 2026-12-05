### Rust PG server: a scan gated by a contradictory WHERE is as wide as its relation's target list

When a single relation's WHERE contradicts itself (`where a = 3 and a = 4`),
`EXPLAIN` prints a `Result` with `One-Time Filter: false` over the scan. As
in PostgreSQL's `create_gating_plan`, the Result now carries the query's
select list and the scan beneath it returns its relation's own target list:
the columns read above it, and the key a removed LEFT JOIN's ON read.

#### Fixed

- `explain select e.b from e left join k on e.a = k.a where e.a = 3 and
  e.a = 4` printed the gated `Seq Scan on e` at width 3. PostgreSQL 15.20
  prints 7, because the removed join's `e.a` stays in the scan's target
  list. A `count(*)` over it printed 0 where PostgreSQL prints 4.
- A computed select list over a contradictory WHERE (`select e.b || 'x'
  from e where a = 3 and a = 4`) gave the gated scan the computed entry's
  width (32). The scan returns only the column it reads, at width 3.
- Fixes RP-1597 (`tests/backlog/test_rp_explain_costs.py::test_plan[a removed join's key is in a contradictory scan's width]`,
  with the count, the repeated key and the sorted variants beside it).
- Fixes RP-2025 (`tests/backlog/test_rp_explain_costs.py::test_plan[a contradictory scan under a computed select list returns its columns]`).
