### Rust PG server: a two-table LEFT JOIN planned as a right join returns its rows in that plan's order, and a join never matches a NULL key

A LEFT JOIN of two analysed tables on one column equality now returns its
rows in the order of the plan EXPLAIN draws for it, as PostgreSQL 15 does.
Over `n`, 20 rows with every odd key NULL, `select n.b, k.b from n left
join k on n.a = k.a` is a Merge Right Join: the ten matched rows now come
in key order, then the NULL keys' rows in the order PostgreSQL's sort
leaves them (`x11, x3, x5, ...`). A Hash Right Join's rows now come in the
order its probes run: each probing row's matches newest first, then the
preserved rows nothing matched, in the hash table's order. Before, both came
grouped by the preserved side, as written: the executor's own join method
declines over a table's measured statistics, so the plan was never applied.
Where EXPLAIN's estimator picks either right join for such a join, the
executor now takes the same pick, unless PostgreSQL removes the join. Where
that pick differs from PostgreSQL's plan, the rows follow the server's plan
until its costing is fixed (RP-2039, filed: a LEFT join of a few preserved
rows into a non-unique index is drawn as a Merge Right Join where
PostgreSQL hashes them).

Found along the way: a two-table join on one equality matched a NULL key
on one side to a NULL key on the other, so `select n.b from r join n on
r.a = n.a` returned rows PostgreSQL does not, and a LEFT join's NULL-key
rows were not NULL-extended. `=` is strict there now, as everywhere else.

#### Fixed

- A narrow LEFT join over analysed tables that EXPLAIN plans as a Hash or
  Merge Right Join returns its rows in that plan's order, and a merge right
  join of unanalysed tables is no longer streamed as written.
- A narrow join never matches a NULL key.

Fixes RP-1617 (tests/backlog/test_rp_explain_costs.py::test_plan[rows of a merge right join put null keys last], tests/backlog/test_rp_explain_costs.py::test_plan[rows of a hash right join into a repeated index alternate], tests/backlog/test_rp_explain_costs.py::test_plan[rows of a left join merging a repeated index follow its plan])

Fixes RP-2037 (tests/backlog/test_rp_explain_costs.py::test_plan[a narrow join matches no null key], tests/backlog/test_rp_explain_costs.py::test_plan[a narrow left join null-extends a null key], tests/backlog/test_rp_explain_costs.py::test_plan[a narrow left join counts no null key's match])
