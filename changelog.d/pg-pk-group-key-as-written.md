### EXPLAIN groups a primary-key GROUP BY by the key as written

`explain select a, b from k group by a`, with `a` the primary key, printed
`Group Key: a, b`; PostgreSQL 15 prints `Group Key: a`.

#### Fixed

- A column functionally dependent on a grouped primary key (RP-280) is
  still grouped by in the executor, which leaves the groups as they are,
  but it is marked as no key of the plan: PostgreSQL's
  `check_functional_grouping` only records the dependency. EXPLAIN prints,
  sorts and prices the grouping by the written keys alone. Fixes RP-2147
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a primary key grouping keeps its written key]`,
  `[a primary key grouping keeps its written key under an aggregate]`).
