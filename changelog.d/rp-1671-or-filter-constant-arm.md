### Rust PG server: a three-table join's OR filter with a constant arm is searched

A WHERE conjunct over two of three joined tables is a join filter, and the
join order search prices it from the tables' statistics. One arm of an OR
can compare a column with a constant, as in `(f.c <> s.c or f.c = 3)`.
When the tables were analysed, the search could not estimate that arm and
declined the whole join. The tables were then joined in the FROM list's
order, and EXPLAIN printed a Hash Join with every clause as a `Join
Filter` and no `Hash Cond`. Now the arm is `var_eq_const` over the
column's statistics: the frequency of a most common value, or the share
left to the other values (`eqsel`). The OR combines its arms as
`clauselist_selectivity_or` does. The search picks PostgreSQL's order,
and the rows come out in it.

#### Fixed

- `explain (costs off) select f.a, e.a, s.a from f, e, s where e.a = s.a
  and f.a = e.a and (f.c <> s.c or f.c = 3)` over analysed tables hashes
  `e` joined to `s` under a Hash Join of `f` on `(f.a = e.a)`, with the
  OR as its `Join Filter`, as PostgreSQL 15.20 does. A constant that no
  most common value holds, and the constant arm written first, plan
  alike.
- Fixes RP-1671 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way comma join with an or filter is searched]), with regression scenarios tests/backlog/test_rp_explain_costs.py::test_plan[a three-way comma join's or filter compares a value no mcv holds] and tests/backlog/test_rp_explain_costs.py::test_plan[a three-way comma join's or filter is searched with its constant arm first].
- Files RP-2038: with a WHERE conjunct over all three tables, the search
  picks another order than PostgreSQL.
