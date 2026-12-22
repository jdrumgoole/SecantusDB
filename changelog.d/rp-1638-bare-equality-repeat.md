### An equality repeated by a bare column name is one join clause

The Rust PostgreSQL server now matches a bare column name in a repeated
join equality to the column it names, as PostgreSQL's
`process_equivalence` compares resolved columns: `on g.x = k.a and x = k.a`
(or the bare form in the ON and the qualified one in the WHERE) is a single
`Hash Cond: (g.x = k.a)`, and the join is priced as PostgreSQL 15.20 prices
it. A bare name is resolved only when one stored table in its scope has it;
a CTE or a non-table in scope, or an ambiguous name, leaves it as written.

#### Fixed

- Fixes RP-1638 (tests/backlog/test_rp_explain_costs.py::test_plan[an on equality repeated by its bare name], tests/backlog/test_rp_explain_costs.py::test_plan[an on's bare equality repeated by the where])
