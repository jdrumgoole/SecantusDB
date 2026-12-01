### Rust PG server: a LEFT JOIN whose WHERE fixes its outer key is PostgreSQL's plan beside further ON clauses, as an anti join and across integer types

`explain select * from e left join k on e.a = k.a and e.b = k.b where
e.a = 3` is now the priced plan PostgreSQL 15 chooses: the constant
filters both tables, and the clauses print in PostgreSQL's order, the
fixed key's equality before the other equalities and after a join filter
that costs no more. So is the same join beside `e.b < k.b` or `<>`, with
`k.a is null` in the WHERE (a `Nested Loop Anti Join` or `Hash Anti
Join`), and where the keys are two integer types. Before, each was
printed with every cost zero. Where the WHERE sets a key on the
preserved side to two constants, the plan is the bare `Result` with
`One-Time Filter: false`.

#### Fixed

- EXPLAIN of a two-table LEFT JOIN whose WHERE fixes its outer key, beside
  further ON clauses, as an anti join, over keys of two integer types, or
  under two different constants.
  Fixes RP-1495 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside a second equality], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside a join filter], tests/backlog/test_rp_explain_costs.py::test_plan[an anti join's fixed outer key], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key of another type], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's outer key fixed to two constants])
- EXPLAIN of a join its WHERE contradicts printed `width=0` where the
  select list names columns, and left a Sort or a Limit over it unpriced.
  Fixes RP-1600 (tests/backlog/test_rp_explain_costs.py::test_plan[a contradictory join of a short select list has its width], tests/backlog/test_rp_explain_costs.py::test_plan[a sort over a contradictory join is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a contradictory join is priced])
- A `bigint`, `smallint` or whole `numeric` constant printed unquoted in a
  scan's conditions (`3::bigint`) where PostgreSQL prints `'3'::bigint`.
  Fixes RP-1601 (tests/backlog/test_rp_explain_costs.py::test_plan[a bigint constant past an integer is quoted], tests/backlog/test_rp_explain_costs.py::test_plan[typed constants written as strings are quoted])
