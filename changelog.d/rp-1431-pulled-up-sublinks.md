### Rust PG server: an `IN (SELECT ...)` or `EXISTS` in the WHERE makes an outer join inner, as PostgreSQL's semijoin does

PostgreSQL turns an `IN` / `= ANY (SELECT ...)` or an `EXISTS` that is a
top-level conjunct of the WHERE into a semijoin (`pull_up_sublinks`), and
the semijoin's quals then reduce an outer join below it as an inner join's
would. `select ... from e left join s on e.a = s.a where exists (select 1
from e e9 where e9.a = s.a)` is an inner join there. The server took any
subquery to prove nothing, so the join stayed a LEFT join. The rows were
the same; the plan and its costs were not.

It now follows `convert_ANY_sublink_to_join` and
`convert_EXISTS_sublink_to_join` and their conditions. Compared with
PostgreSQL 15.20 on 73 shapes, the join kinds and rows match on 69. The
other four are filed, with a fifth difference the comparison found, each
with an open gap test: RP-1976 (`NOT NOT EXISTS` is folded before the
pull-up), RP-1977 (a subquery reading the outer row in both its JOIN ON
and its WHERE raises 42P02), RP-1978 (`text[] || NULL::text` drops the
NULL element, a wrong answer), RP-1979 (`LIKE ANY` is refused) and RP-1980
(a FULL join reduced to RIGHT is drawn as LEFT).

#### Fixed

- A WHERE's `x IN (SELECT ...)` or `x op ANY (SELECT ...)` over an
  uncorrelated subquery, whose test expression calls nothing volatile,
  proves what `x op <the subquery's column>` does. A row test is read
  column by column.
- A WHERE's `EXISTS (...)` proves what its subquery's WHERE does, read over
  the outer query's relations only. A name the subquery binds itself
  (`exists (select 1 from s where s.a = e.a)` reads its own `s`) proves
  nothing. The subquery must be one `simplify_EXISTS_query` can drop the
  select list of: no aggregate, HAVING, window, set-returning target, set
  operation, OFFSET, FOR UPDATE or WITH, and no LIMIT but a positive or
  NULL constant. Its WHERE must read the outer row, nothing else in it
  may, and that WHERE may not call anything volatile.
- An EXISTS or IN nested in that WHERE is pulled up in turn when it reads
  one level only. A NOT EXISTS, a sublink under an OR, a NOT or `IS
  TRUE`, and an `ALL` prove nothing, as on PostgreSQL.
- In an ON, an inner join's sublink is pulled up over either side, and an
  outer join's only over its nullable side. `... left join (s left join
  e e2 ...) on ... and exists (select 1 from e e9 where e9.a = e2.a)`
  makes the lower join inner.

Fixes RP-1431 (tests/backlog/test_rp_nonnullable.py::test_a_pulled_up_subquery_reduces_the_join, tests/backlog/test_rp_nonnullable.py::test_a_sublink_reduces_the_join_as_pull_up_sublinks_does, tests/backlog/test_rp_nonnullable.py::test_an_on_sublink_reduces_the_join_below_it)
