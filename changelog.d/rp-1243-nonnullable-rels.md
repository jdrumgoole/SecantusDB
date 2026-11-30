### Rust PG server: a strict WHERE makes an outer join inner, and `IS DISTINCT FROM` in a join returns the right rows

PostgreSQL makes an outer join an inner one when the WHERE, or an ON above
it, cannot accept a NULL-extended row (`reduce_outer_joins`). The server did
this only for a comparison of columns, casts and arithmetic, and for `IS NOT
NULL`. It now reads a condition as PostgreSQL's
`find_nonnullable_rels_walker` does, with each function's strictness taken
from PostgreSQL 15's catalog or its CREATE FUNCTION. Each rule was compared
with PostgreSQL 15.20, the rows as well as the plans.

Testing this found a wrong answer in joins of two tables, also fixed here.

#### Fixed

- **A join of two tables whose select list names columns ran `IS DISTINCT
  FROM`, `NULLIF` and `= ANY ('{...}')` as `=`.** `select e.a, s.a from e
  join s on e.a = s.a where s.b is distinct from 'v1'` returned the rows
  where `s.b` is `'v1'`. `= ALL`, a comparison such as `> ANY`, and the same
  forms as the join's ON were affected too. `select *` and `count(*)` were
  not.
- A cast to a domain was taken as strict, so `... e left join s ... where
  s.a::posnn > 1`, with `posnn` a NOT NULL domain, returned rows. It is now
  PostgreSQL's 23502.
- A LEFT, RIGHT or FULL join is reduced, and its condition filters that
  side's scan, for a strict function or operator (`length(s.b) > 1`, LIKE,
  a regular expression, text `||`, a json operator), an IN list, `= ANY`, a
  boolean column or `IS TRUE`, a row `=` or `<>`, and an AND, OR or NOT of
  these. An OR proves only what each of its arms does. `EXPLAIN` prints the
  inner join and, where it prices that join, PostgreSQL's costs.

Fixes RP-1243 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join beside a strict expression over its nullable side is inner], tests/backlog/test_rp_nonnullable.py::test_a_conjunct_reduces_the_join_only_where_it_is_strict)
Fixes RP-1414 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join beside an or strict in its nullable side is inner])
Fixes RP-1433 (tests/backlog/test_rp_nonnullable.py::test_a_domain_cast_of_the_nullable_side_sees_its_null_rows)
Fixes RP-1434 (tests/backlog/test_rp_nonnullable.py::test_only_an_operator_is_read_as_one_in_a_two_table_join)
