### Rust PG server: an array subscript is priced, and a NULL array concatenates as empty

PostgreSQL charges nothing for reading an array element beyond the
array and its subscripts, so `where ar[1] = 5 and txt is null` tests
the cheaper `txt is null` first. The Rust PostgreSQL server could not
price a subscripted condition, and kept the order it was written in. It
now prices subscripts, array comparisons, `ARRAY[...]` constants and
array concatenation as PostgreSQL 15.20 does.

`'p' || NULL::text[]` and `NULL::text[] || 'p'` now answer `{p}`, as
PostgreSQL's `array_prepend` and `array_append` do; they answered NULL.

#### Fixed

- EXPLAIN orders and prices a subscripted condition. Fixes RP-1611
  (`tests/backlog/test_rp_found_rp1352.py::test_explain_orders_a_subscripted_qual_by_cost`,
  `tests/backlog/test_rp_nonnullable.py::test_explain_prices_a_subscript`).
- An element concatenated with a NULL array is a one-element array
  (`tests/backlog/test_rp_nonnullable.py::test_a_null_array_beside_its_element_is_appended_to`).
