### Rust PG server: `MERGE` and `DROP TRIGGER | RULE | POLICY` act on the table they name, and a missing `public.` relation is named as written

**`MERGE INTO s.t` wrote `public.t`, and `DROP POLICY p ON s.t` dropped
`public.t`'s policy**, when both schemas had a table of the name. The pass
that resolves each relation to its schema (`qualify`) did not reach these
references, so they were read by their bare name. It reaches them now. It
also keeps a `public.` qualifier on a relation `public` does not hold, so
the error names it as the statement wrote it.

#### Fixed

- `MERGE` writes the target it names: `merge into s.t` wrote `public.t`,
  and `merge into public.t` with `s` first on `search_path` wrote `s.t`. A
  missing SET column's 42703 is worded and placed as PostgreSQL's.
- `DROP TRIGGER`, `DROP RULE` and `DROP POLICY` find the object on the
  table they name, through `search_path` when it is unqualified. They
  look for the table first: 42P01, or 3F000 for a missing schema, and
  with `IF EXISTS` PostgreSQL's notice. So does `ALTER TRIGGER ... RENAME`.
- `s.t TABLESAMPLE ...`, `CREATE TABLE ... (LIKE s.t)` and `CLUSTER s.t`
  use `s.t`, not `public.t`.
- A missing `public.nosuch` is 42P01 `relation "public.nosuch" does not
  exist`, not `relation "nosuch"`, and `public.pg_class` no longer reads
  or alters the catalog.
- A missing relation that a utility statement finds by name (`TRUNCATE`,
  `LOCK`, `COMMENT`, `GRANT`, `CREATE INDEX`, `REFERENCES` and others) is
  reported with no position. A qualified name's position is where the
  name starts, at its schema.

Fixes RP-1363 (tests/backlog/test_rp_found_rp1217.py::test_public_qualified_missing_relation_named_as_written)
Fixes RP-1657 in part (tests/backlog/test_rp_found_rp1362.py::test_public_does_not_hold_the_catalogs)
Fixes RP-1660 (tests/backlog/test_rp_found_rp1363.py::test_merge_writes_the_target_it_names)
Fixes RP-1661 (tests/backlog/test_rp_found_rp1363.py::test_drop_finds_the_object_on_the_table_it_names)
Fixes RP-1662 (tests/backlog/test_rp_found_rp1363.py::test_schema_of_a_relation_the_walk_missed)
Fixes RP-1663 (tests/backlog/test_rp_found_rp1363.py::test_relation_found_by_name_has_no_position)
