### Rust PG server: `DROP TYPE t[]` no longer drops `t`, and a DROP of a type looks every name up first

**`DROP TYPE t[]` dropped `t`, and `DROP DOMAIN d[]` dropped `d`**: the
planner read the name and ignored the `[]`. PostgreSQL refuses both. `DROP
TYPE` and `DROP DOMAIN` now look their names up as PostgreSQL's
`RemoveObjects` does, all of them in the statement's order before anything
is dropped, and report each name as the statement wrote it.

#### Fixed

- `DROP TYPE t[]` is 2BP01 `cannot drop type t[] because type t requires
  it`, with CASCADE too, and `DROP DOMAIN d[]` is 42809 `"d[]" is not a
  domain`.
- The 42704 of a missing type has no position, and it and the `IF EXISTS`
  notice keep the name as written (`type "public.nosuch" does not exist`,
  `pg_temp.nosuch`, `nosuch[]`).
- A name in a missing schema is 3F000 `schema "nosch" does not exist`, or
  with `IF EXISTS` PostgreSQL's notice. A name in another database is
  0A000 and one of more than three parts 42601, `IF EXISTS` or not.
- `DROP DOMAIN` of a built-in, a shell type, or an enum or range outside
  `public` is 42809 `"s.e" is not a domain`, not 42704. `DROP TYPE` of
  `int`, `int4` or `pg_catalog.int4` is 2BP01 `cannot drop type integer
  because it is required by the database system`.
- A missing name is reported ahead of an earlier name that cannot be
  dropped, and a type named twice is dropped once.
- `DROP TYPE a, c`, where `c` is a composite type with a field of type
  `a`, drops both. It was 2BP01, the field counted as a dependent.

Fixes RP-1365 (tests/backlog/test_rp_found_rp1218.py::test_drop_missing_type_error)
Fixes RP-1698 (tests/backlog/test_rp_found_rp1365.py::test_drop_of_an_array_type)
Fixes RP-1699 (tests/backlog/test_rp_found_rp1365.py::test_drop_type_qualified_name)
Fixes RP-1700 (tests/backlog/test_rp_found_rp1365.py::test_drop_domain_of_another_kind)
Fixes RP-1701 (tests/backlog/test_rp_found_rp1365.py::test_drop_type_looks_every_name_up_first)
Fixes RP-1708 (tests/backlog/test_rp_found_rp1365.py::test_drop_type_with_its_composite)
