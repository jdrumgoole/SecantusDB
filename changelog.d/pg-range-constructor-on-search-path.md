### Rust PostgreSQL server: a range's constructor is found by its bare name on the search path

`secantusd-pg` looks up a bare call to a user range's constructor the way
PostgreSQL looks up any function: on the routine search path, `pg_catalog`
first unless the path places it. A range made in a schema other than
`public` is now constructed by its bare name while that schema is on the
path, as PostgreSQL 15.20 does.

#### Fixed

- With `r` a range of schema `s` and `s` on the search path, `select r(1,
  2)` was 42883 `function r(integer, integer) does not exist`; it now
  answers `[1,2)`, and its multirange's constructors are found the same
  way. A `public` range's constructor is no longer reached by its bare name
  when `public` is off the path (42883, as on PostgreSQL).
- When two schemas on the path each hold a range of the called name, the
  constructor is chosen by the arguments' types (`func_get_detail`), not
  by the earlier schema alone: `p(1, 2)` with `s.p` over `int8` ahead of
  `public.p` over `int4` is `public.p`'s.
- Fixes RP-1397 (`tests/backlog/test_rp_found_rp1222.py::test_range_constructor_on_the_path`).
  Files RP-1932: an unknown function over a user range's constructor is
  reported as the constructor
  (`tests/backlog/test_rp_found_rp1397.py::test_unknown_function_over_a_user_range_constructor`).
