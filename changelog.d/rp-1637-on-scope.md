### An ON reads the outer query's table when only a later item has the name

A subquery's JOIN ... ON now sees only its own join's two sides and the
queries around it, as PostgreSQL's `transformFromClauseItem` gives it.

#### Fixed

- `select e.a, (select count(*) from (f join k on e.a = k.a) join (select 7
  as a) e on e.a = k.a) from e` was 42P01 `missing FROM-clause entry for
  table "e"`: the inner ON's `e` was taken for the subquery's later item.
  It is now the outer query's `e`, and the query answers as PostgreSQL 15.20
  does.

Fixes RP-1637 (tests/backlog/test_rp_found_rp1314.py::test_an_on_names_the_outer_table_a_later_item_shadows)
