### Rust PG server: a hash join over an analysed table returns each row's matches newest first, as PostgreSQL's does

`select (array_agg(m2.b))[1:3] from m left join m m2 on m.a = m2.a and
m.b < m2.b where m.a = 3`, with `m` analysed, is now `{v993,v983,v973}`
as on PostgreSQL 15: its Hash Left Join pushes each hashed row onto the
head of its bucket's chain, so a probe finds the newest first. Before, a
join over an analysed table came out as written (`{v33,v43,v53}`),
whatever plan EXPLAIN printed for it: the executor's own join method
declines over measured statistics and left the rows unordered. A two-table
LEFT or inner join read as joined rows (one with a further ON clause or a
join filter, and any aggregate over a join) now takes the plan EXPLAIN's
estimator picks where that plan hashes the right side, and reads that side
in its hash table's order. A table that would outgrow the buckets or the
memory its estimate sized keeps the old order.

#### Fixed

- A LEFT JOIN over an analysed table hashed on its nullable side, beside a
  join filter, returned each row's matches oldest first.
  Fixes RP-1598 (tests/backlog/test_rp_explain_costs.py::test_plan[rows of a hash left join with a join filter come newest first], tests/backlog/test_rp_explain_costs.py::test_plan[rows of a hash left join with a not-equal filter come newest first], tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate of an expression over a hash left join reads it newest first])
- The same for an inner Hash Join over an analysed table.
  Fixes RP-2026 (tests/backlog/test_rp_explain_costs.py::test_plan[rows of an analysed hash join come newest first])
