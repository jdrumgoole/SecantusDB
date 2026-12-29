### A view over `generate_series` with a smallint bound prints its coercion

`pg_get_viewdef` of a user view whose FROM list calls `generate_series`
over integers of different widths now prints it as PostgreSQL 15.20 does:
the overload the arguments promote to, the coercion of the narrower ones
(`(c.relnatts)::integer`), and `LATERAL`, as its arguments name an earlier
FROM item. The view was printed as written before.

#### Fixed

- A function in FROM now sees the items before it when the view is
  printed, and `generate_series` over `smallint`, `integer`, `bigint` and
  `numeric` arguments resolves to the overload they promote to.

Fixes RP-1711 (tests/backlog/test_rp_found_rp798.py::test_viewdef_of_a_series_to_a_smallint_column)
