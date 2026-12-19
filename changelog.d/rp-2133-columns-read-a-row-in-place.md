### A select list reads a subquery's array once, however many columns read it

Each select-list expression over a FROM subquery's column copied the row's
value to read it, and kept that copy in its own scratch slots until the
next row: over `(select array_agg(e.a) x from e join f on e.a > f.a)`, an
array of 194,950 integers, three columns reading `x` raised the server's
memory by 86 MB. An expression now reads the row's fields where they lie,
as `apply_row_expr_in_place` already did for an expression over an
aggregate, and `cardinality`, `array_length`, `array_upper`, `array_lower`,
`array_ndims` and `array_dims` of a column read its array without copying
it: 44 MB, the array held once, as PostgreSQL's Vars read the row's slot.

The two-subscript regression test of RP-1227 had sat at its 64 MB bound
since it landed (65 to 66 MB here, 71 MB once on CI's Linux runner); it now
reads 45 MB.

#### Fixed

- RP-2133, found and fixed here
  (`tests/backlog/test_rp_join_memory.py::test_columns_over_a_subquerys_array_hold_it_once`;
  `tests/backlog/test_rp_join_memory.py::test_a_subscript_of_array_agg_over_a_join_holds_only_its_values`
  is back under its bound).
