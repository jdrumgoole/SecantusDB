### EXPLAIN pulls up a FROM-less subquery alone in FROM

`explain select * from (select 1 as a, 2 as b) s`, and `with c as (select
1 as a) select * from c` when the CTE is read once and inlined, now draw
the `Result` PostgreSQL's `pull_up_simple_subquery` leaves, priced, under
VERBOSE with `Output: 1, 2`, instead of an unpriced `Subquery Scan` over
it. A one-row subquery of named constants was pulled up only beside
another FROM item before (RP-1107); alone, a bare name of one of its
columns is that column's constant too, so `select a + 1 from (select 1
as a) s` and an outer WHERE fold as PostgreSQL folds them.

#### Fixed

- Fixes RP-2132
  (`tests/backlog/test_rp_found_rp303.py::test_a_from_less_subquery_alone_is_pulled_up`).
  The subqueries of other shapes (a LIMIT, a set-returning function,
  VALUES, a whole-row reference, an aggregate or GROUP BY over one, two of
  them, a WHERE of its own) are filed as RP-2134.
