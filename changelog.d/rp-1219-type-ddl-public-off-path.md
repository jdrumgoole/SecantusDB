### Rust PG server: a type DDL statement no longer reaches `public` when the search path does not

With `public` off the search path, a bare type name in `DROP TYPE`,
`DROP DOMAIN`, `ALTER TYPE`, `ALTER DOMAIN` or `COMMENT ON TYPE` / `DOMAIN`
now finds nothing, as PostgreSQL's `LookupTypeName` does, since it searches
only the path. The statement is 42704 `type "t" does not exist`, with no
position, and under `DROP ... IF EXISTS` it sends the `does not exist,
skipping` notice and leaves the type alone. Before, `public` kept its types
under their bare names, so `set search_path = s; drop type if exists t`
dropped `public.t`, and `ALTER` and `COMMENT` changed it.

A composite type created as `public.c` (`create type public.c as (a int)`)
is now the same type a bare `c` names. Before, it was a second entry that
`drop type c` could not reach, and an enum of its name could be made beside
it.

#### Fixed

- `secantus-pgplan`: `resolve_type_names` reports a DDL statement's bare
  type that only `public` holds, with `public` off the path, as not found
  (unpositioned), and a `DROP` with `IF EXISTS` skips it with its notice.
  Fixes RP-1219 (tests/backlog/test_rp_found_rp1085.py::test_bare_drop_type_misses_public_off_path,
  tests/backlog/test_rp_found_rp1085.py::test_bare_type_ddl_misses_public_off_path).
- `secantus-pgplan`: `CREATE TYPE public.c AS (...)` keys the composite as
  an unqualified one is, as an enum and a range already were.
  Fixes RP-1368 (tests/backlog/test_rp_found_rp1219.py::test_public_qualified_composite_is_public_type).
- Filed RP-1369: a composite type `public` holds is still reached as a
  relation by `ALTER TYPE ... ATTRIBUTE` with `public` off the path
  (tests/backlog/test_rp_found_rp1219.py::test_hidden_composite_attribute_ddl).
- Filed RP-1370: `COMMENT ON COLUMN` of a composite type's attribute is
  42P01 (tests/backlog/test_rp_found_rp1219.py::test_comment_on_composite_column).
- Filed RP-1371: a notice the planner raises is sent after the executor's,
  so a multi-name `DROP ... IF EXISTS` reports its skips out of order
  (tests/backlog/test_rp_found_rp1219.py::test_drop_if_exists_notices_in_order).
