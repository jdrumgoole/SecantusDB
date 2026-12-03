### Rust PG server: a routine named `pg_catalog.x` is looked for in `pg_catalog` alone

A routine name qualified with `pg_catalog` lost its qualifier, so the
lookup searched the whole path and reached a `public` routine of the same
name: `select pg_catalog.f()` called `public.f`, `CALL pg_catalog.p()` ran
`public.p`, and `DROP FUNCTION pg_catalog.f()` dropped `public.f`. As in
PostgreSQL's `LookupExplicitNamespace`, such a name now searches
`pg_catalog` only, which finds a built-in or a routine made there, and
anything else is 42883 naming `pg_catalog.f`.

#### Fixed

- A call, `CALL`, `DROP`, `ALTER`, `GRANT` or `COMMENT ON` naming a
  routine `pg_catalog.x`, where `x` is no built-in, no longer reaches
  `public.x`. Fixes RP-1403
  (tests/backlog/test_rp_found_rp1222.py::test_pg_catalog_call_does_not_reach_public,
  tests/backlog/test_rp_found_rp1222.py::test_pg_catalog_qualifier_reaches_only_pg_catalog).
- `'schema.f'::regproc` looks in that schema alone (3F000 when it does not
  exist), built-ins included for `pg_catalog`: `'pg_catalog.f'` missed a
  function made in `pg_catalog`, and `'public.upper'` found the built-in.
  Its 42883 and 42725 print the input as written, at the literal's
  position (`function "public.f" does not exist`, not `"f"`). Fixes
  RP-1957
  (tests/backlog/test_rp_found_rp1222.py::test_regproc_qualified_name_is_searched_in_its_schema).
- `DROP FUNCTION s.f` or `ALTER FUNCTION s.f` with no argument list names
  the routine with its schema in `could not find a function named` (42883)
  and `function name ... is not unique` (42725), as `NameListToString`
  writes it; a user schema's was printed bare. Fixes RP-1958
  (tests/backlog/test_rp_found_rp1222.py::test_routine_lookup_errors_name_the_schema).
