### Rust PG server: a set operation's type errors name an array type as `integer[]`

A set operation's 42804 and 42846 errors now name an array type the way
PostgreSQL's `format_type_be` does, by its element and `[]`. Before, they
used the type's internal name. `select 1 union select array[1]` is
`UNION types integer and integer[] cannot be matched`, where it was
`... integer and _int4 ...`. `select array[1] union select
array['a'::text]` is `UNION could not convert type text[] to integer[]`.
A user type's array is named the same way (`rp1176m[]`).

#### Fixed

- `unify_set_op_type` and `check_set_op_conversion` (secantus-pg) name
  each side through `format_wire_type`. It names an array by its element
  and `[]`, at any depth, and anything else through `display_type`.

Fixes RP-1176 (tests/backlog/test_rp_found_rp1087.py::test_set_op_error_names_an_array_type_by_its_element, tests/backlog/test_rp_found_rp1087.py::test_set_op_error_names_a_user_array_type_by_its_element)
