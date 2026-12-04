### Rust PG server: EXPLAIN orders a LEFT JOIN's filter by its ON's equivalence classes

An ON conjunct of a LEFT JOIN that names only the nullable side is an
equivalence class like a WHERE equality, created where the ON writes it, so
the equality a class constant generates for that side now takes its place
among them: `e2 left join e on e.a = e2.a and e.b = 'v3' where e2.a = 3`
filters `e` by `((a = 3) AND (b = 'v3'::text))`, as PostgreSQL 15 does,
where it printed `b` first.

#### Fixed

- `EXPLAIN` of a LEFT JOIN of two tables whose ON has more than one
  conjunct orders the nullable side's class equalities in the order
  PostgreSQL creates their classes, rather than putting the generated one
  last.

Fixes RP-1548 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's class equality goes before its ON's constant])
