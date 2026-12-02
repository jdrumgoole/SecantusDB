### Rust PG server: `"bit"`, the type with no modifier, keeps every bit

`'101'::"bit"` is `101` on PostgreSQL, as is `'101'::pg_catalog."bit"`:
the quoted name is `bit` with no modifier, where a bare `bit` is the
grammar's `bit(1)`. `secantusd-pg` cut both to `1`, and so cut the value
of every routine parameter of type `bit`, whose modifier is dropped.

#### Fixed

- An explicit cast to `bit` with no modifier leaves the value as it is,
  as `bit()` does for a `len <= 0`; `'101'::bit` is still `1`. A
  `CREATE TABLE AS` column typed `"bit"` keeps the value too.
- PL/pgSQL binds a parameter or variable of type `bit` as `"bit"` rather
  than `bit`, so `f(x bit(3))` called with `'101'` reads `101`, as do a
  `bit[]` parameter's elements, a variable declared `"bit"` or
  `pg_catalog.bit`, and an assignment to the parameter. A variable
  declared with a bare `bit` is still `bit(1)` and refuses a longer
  string (22026).
- A SQL function binds a parameter of type `bit` named in its body the
  same way: `f(x bit)` returning `x::text || length(x)` answers `1013`
  for `'101'`, not `11`.
- Fixes RP-1471 (`tests/backlog/test_rp_found_rp1233.py::test_quoted_bit_has_no_length`).
