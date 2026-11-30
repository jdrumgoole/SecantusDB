### A view's untyped literal at an `"any"` parameter prints as PostgreSQL's

`pg_get_viewdef` on the Rust PostgreSQL server now prints an untyped
literal passed to an `"any"` parameter the way PostgreSQL 15 does. A view
over `concat(t, 'x')` reads back as `concat(p.t, 'x')`, and
`pg_typeof(NULL)` as `pg_typeof(NULL::unknown)`. Before, both were cast to
`text`, which is the rule for a polymorphic parameter like `max('x')`.

#### Fixed

- `secantus-pgplan` (`ruleutils.rs`): `concat`, `concat_ws` and `format`
  after their first parameter, `pg_typeof` and `count` take an untyped
  string as `unknown` and print it bare, and print an untyped NULL as
  `NULL::unknown` (`get_const_expr`). `concat_ws`'s and `format`'s first
  parameter is `text` and still casts. A polymorphic parameter
  (`max('x')`, `array_agg`) still resolves the literal to text.

Fixes RP-1224 (tests/backlog/test_rp_found_rp1095.py::test_pg_get_viewdef_keeps_an_untyped_literal_at_an_any_parameter)
