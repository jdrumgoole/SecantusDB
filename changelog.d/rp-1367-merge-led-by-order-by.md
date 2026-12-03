### Rust PG server: a merge join on several clauses is led by the ORDER BY's clause

`EXPLAIN` of an inner join on several equalities ordered by a bare column
of one of them (`e join e e2 on e.a + 1 = e2.a + 2 and e.b = e2.b order by
e.b`) now draws PostgreSQL's plan: the Merge Join with no Sort over it,
its `Merge Cond` and each input's Sort Key led by the ordered clause, as
`select_outer_pathkeys_for_merge` adopts the query's pathkeys. A `DESC` or
`NULLS FIRST` direction marks only that lead key (`e.b DESC, ((e.a +
1))`). It was an unpriced Sort over an unpriced Hash Join.

#### Fixed

- Fixes RP-1367 (tests/backlog/test_rp_explain_costs.py::test_plan[a join on an expression pair and a column pair ordered by the column])
