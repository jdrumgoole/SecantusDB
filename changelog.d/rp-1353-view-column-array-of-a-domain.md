### A view column over an array of a user type is in `pg_attribute`, and arrays meet on PostgreSQL's common type

The Rust PostgreSQL server left a view column out of `pg_attribute` when it
was an array of a domain, an enum, a composite or a range. It also had no
rule for two array types that meet, as in `ARRAY[ARRAY[dd], ARRAY[k]]` or
`COALESCE(domain_array, int_array)`, so it typed the result wrongly, refused
it, or returned an element that the domain's CHECK refuses. Each now follows
PostgreSQL 15's `select_common_type` and `coerce_to_common_type`.

#### Fixed

- A view column of a user type's array has its `pg_attribute` row, read
  from the column type's own oid.
- Two array types coerce as their elements do, a domain element as its
  base, and the first stays when they coerce each way: over a domain
  `dint` of `int`, `ARRAY[ARRAY[dd], ARRAY[k]]` is `dint[]` and
  `ARRAY[ARRAY[k], ARRAY[dd]]` is `integer[]`. `pg_get_viewdef` prints the
  coercion of the whole sub-array, `(ARRAY[u.k])::dint[]`.
- `ARRAY`, `COALESCE`, `CASE`, `GREATEST`, `LEAST` and `VALUES` coerce an
  array's elements to that type and check a domain's constraints:
  `coalesce(null::dpos[], array[-1])` is 23514, where it returned `{-1}`.
  An untyped literal is read by the array type's input function.
  `ARRAY[ARRAY[1], ARRAY[1.5]]` is a `numeric[]`, where it was 42846.
- A `CASE` resolves its type from its `ELSE` first, and by the full
  implicit-cast rule: `case when true then 'a'::varchar else 'b'::text
  end` is `text`. A `char(n)` branch of a `text` one loses its padding.

Fixes RP-1353 (tests/backlog/test_rp_found_rp1226.py::test_view_column_over_an_array_of_a_domain, tests/backlog/test_rp_found_rp1353.py::test_view_over_an_array_of_a_domain_mixed_with_its_base)
Fixes RP-1620 (tests/backlog/test_rp_found_rp1353.py::test_view_column_of_a_user_types_array)
Fixes RP-1621 (tests/backlog/test_rp_found_rp1353.py::test_an_array_is_coerced_to_the_common_array_type)
Fixes RP-1622 (tests/backlog/test_rp_found_rp1353.py::test_a_cases_else_is_the_first_of_its_types)
