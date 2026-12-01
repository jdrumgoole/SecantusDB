### Rust PG server: DDL no longer changes a table the search path does not reach, or another schema's table of the same name

With `public` off the search path, a statement that names a composite type
of `public` as a relation is now 42P01 `relation "c" does not exist`, as on
PostgreSQL. Before, it was 42809 `"c" is a composite type`, and `ALTER TYPE
c RENAME ATTRIBUTE` renamed the hidden type's attribute. Many other DDL
statements had the same fault and changed `public`'s relation.

Some statements also run others of their own, and looked those tables up
through the session's search path. **This could lose data.** With
`search_path = s` and a table `s.p`, a `TRUNCATE`, `DROP` or `DETACH` of a
partition of `public.p` deleted matching rows from `s.p`. `DROP TYPE ...
CASCADE` dropped an unrelated table that had its typed table's name. These
statements now always use the stored table.

#### Fixed

- `secantus-pgplan`, `secantus-pg`: a relation the search path misses is an
  error of its own (`Error::NotOnPath`), so the server no longer looks it up
  again as a composite type. `ALTER TYPE ... RENAME ATTRIBUTE` of a missing
  relation is 42P01, not 42704.
  Fixes RP-1369 (tests/backlog/test_rp_found_rp1219.py::test_hidden_composite_attribute_ddl,
  tests/backlog/test_rp_found_rp1369.py::test_hidden_composite_is_no_relation,
  tests/backlog/test_rp_found_rp1369.py::test_qualified_composite_off_path).
- `secantus-pgplan`: with `public` off the path, `ALTER ... RENAME`, `ALTER
  SEQUENCE`, `CREATE` / `ALTER POLICY`, `CREATE STATISTICS`, `ALTER
  PUBLICATION`, `REINDEX`, `INHERITS`, `PARTITION OF`, `ATTACH PARTITION`,
  `LIKE` and `REFERENCES` no longer reach `public`'s relation by its bare
  name. `IF EXISTS` skips it, `ALTER TABLE IF EXISTS` included, which was
  42P01. `CREATE RULE`'s error has no position.
  Fixes RP-1677 (tests/backlog/test_rp_found_rp1369.py::test_by_name_statement_misses_public_off_path,
  tests/backlog/test_rp_found_rp1369.py::test_if_exists_skips_public_off_path,
  tests/backlog/test_rp_found_rp1369.py::test_if_not_exists_looks_nothing_up).
- `secantus-pg`: a statement the server runs itself names a `public`
  relation with its schema. This covers cascades to typed tables, a
  partition's rows, `CLUSTER`, expression defaults, transition tables and
  a view's catalog columns. Each failed with `public` off the path, or used
  another schema's relation of the same name.
  Fixes RP-1678 (tests/backlog/test_rp_found_rp1369.py::test_cascade_reaches_the_typed_table,
  tests/backlog/test_rp_found_rp1369.py::test_partition_statement_reaches_its_parent,
  tests/backlog/test_rp_found_rp1369.py::test_other_internal_statements_reach_the_stored_relation).
- `secantus-pg`: `ALTER TABLE IF EXISTS ... RENAME CONSTRAINT` skips a
  missing table with its notice.
  Fixes RP-1679 (tests/backlog/test_rp_found_rp1369.py::test_rename_constraint_if_exists).
- Filed RP-1680: a policy outlives its table and does not follow its rename
  (tests/backlog/test_rp_found_rp1369.py::test_policy_follows_its_table).
- Filed RP-1681: `to_regclass`, `pg_relation_size` and a self-reference
  still reach `public` with `public` off the path
  (tests/backlog/test_rp_found_rp1369.py::test_name_still_reaching_public_off_path).
- Filed RP-1682: some statements that name a composite type as a relation
  answer wrongly (tests/backlog/test_rp_found_rp1369.py::test_composite_type_as_a_relation).
- Filed RP-1683: a by-name statement on a missing schema's relation is
  42P01, not 3F000
  (tests/backlog/test_rp_found_rp1369.py::test_by_name_statement_of_a_missing_schema).
