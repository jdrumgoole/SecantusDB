### EXPLAIN prices a nested loop of two small tables joined on several clauses

`explain select o.c, o2.c from o join o o2 on o2.a = o.a and o2.c = o.c`,
over a one-row table, printed an unpriced `Hash Join`; the Rust PostgreSQL
server now prints PostgreSQL 15's `Nested Loop`, priced, with every clause
in its `Join Filter`.

#### Fixed

- A two-table inner join whose nested loop comes within the fuzz factor of
  its hash and merge paths is drawn as that nested loop beside further
  equalities and beside a join filter, as it already was on one equality:
  each pair checks every clause, the ON's other conjuncts listed before
  the equalities (`build_joinrel_restrictlist`) unless they cost more.
- Each equality of the `Join Filter` is written in FROM order, as the
  equivalence class rebuilds it (`create_join_clause`), however the ON or
  the WHERE wrote it: `(o.a = o2.a) AND (o.c = o2.c)`.
- Fixes RP-1705 (`tests/backlog/test_rp_explain_costs.py::test_plan[a nested loop of two one-row tables on two equalities]`,
  and the same file's scenarios beside an inequality, a `<>`, in the ON's
  order, with the alias first and as a comma join).
