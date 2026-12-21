### Rust PG server: a field of a composite value can be subscripted in one step

`(c).b[2]` and `(c).b[1:1]` now answer the element and the slice, as
PostgreSQL 15.20 does, instead of 0A000 `this field selection is not
supported yet`.

#### Fixed

- A chain that mixes field names and subscripts is regrouped as
  PostgreSQL's `transformIndirection` reads it: each run of subscripts is
  applied after the field selection before it. A view over one is typed,
  read and printed (`(t.c).b[2]`, with no parentheses of its own over the
  field selection) as on 15.20.

Fixes RP-1605 (tests/backlog/test_rp_found_rp1352.py::test_a_subscripted_field_of_a_composite)
