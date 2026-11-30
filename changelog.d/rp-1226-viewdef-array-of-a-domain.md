### `pg_get_viewdef` prints an `ARRAY[...]` the way PostgreSQL types it

A view over an `ARRAY[...]` constructor now prints the way PostgreSQL 15
prints it. PostgreSQL types the array by `select_common_type` of its
members, so members that are all one domain make an array of that domain,
printed with no relabel: `select array[dd, dd]` over `create domain dint
as int` is `ARRAY[u.dd, u.dd]`. The Rust PostgreSQL server typed the
array by its members' base type and printed
`ARRAY[(u.dd)::integer, (u.dd)::integer]`.

#### Fixed

- An `ARRAY[...]` whose members are all one domain keeps them bare, and
  so do `COALESCE` and `CASE` over such arrays. `= ANY` / `<> ALL` over
  one coerces it to the base's array type, as
  `make_scalar_array_op` does:
  `((u.dd)::integer = ANY ((ARRAY[u.dd, u.dd])::integer[]))`.
- A cast of an `ARRAY[...]` to an array type is handed to its members, as
  `transformTypeCast` hands it: `array[k, k]::bigint[]` is
  `ARRAY[(u.k)::bigint, (u.k)::bigint]`, not a cast of the whole array,
  and `array[]::int[]` is `ARRAY[]::integer[]`, not parenthesised.
- A multi-dimensional `ARRAY[ARRAY[k], ARRAY[k]]` is of its sub-arrays'
  type and prints as written; each sub-array was cast to the element type.

Fixes RP-1226 (tests/backlog/test_rp_found_rp1095.py::test_pg_get_viewdef_keeps_an_array_of_one_domain)
Fixes RP-1350 (tests/backlog/test_rp_found_rp1226.py::test_pg_get_viewdef_of_a_multidimensional_array)
Fixes RP-1351 (tests/backlog/test_rp_found_rp1226.py::test_pg_get_viewdef_of_an_array_cast_to_an_array_type)
