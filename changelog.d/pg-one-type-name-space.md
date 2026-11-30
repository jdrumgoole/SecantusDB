### A schema's types share one name space in `secantusd-pg`, whatever their kind

Every statement that makes, renames or moves a type or a relation now checks
its name against every kind of type in the schema, as PostgreSQL's unique
index on `pg_type` does. Over 242 pairs of a kind holding a name and a
statement taking it, `secantusd-pg` answers as PostgreSQL 15.20 does. A
foreign table is also made in its own schema, and `CREATE FOREIGN TABLE IF NOT
EXISTS` no longer turns an ordinary table into a foreign one.

#### Fixed

- An enum, composite, domain, range, shell or base type could take a name
  another kind held in the same schema, and a table, view or sequence a
  type's: each now gets 42710 `type "t" already exists`, a relation with
  PostgreSQL's hint. A range's multirange holds a name and needs its own
  free. RENAME and SET SCHEMA of a type, and RENAME of a table or view, check
  the same names. A new type, table or view over a shell completes the
  shell, keeping its oid, when the same role made it (42501 otherwise); both
  used to exist side by side. Fixes RP-1220
  (tests/backlog/test_rp_found_rp1085.py::test_type_name_unique_across_kinds_in_schema,
  tests/backlog/test_rp_found_rp1220.py::test_name_taken_by_every_kind).
- A relation's name was checked against only some kinds of relation, and
  without its schema: a composite could take a sequence's or an index's name,
  a sequence a composite's, view's or index's, and some clashes answered
  XX000. Each is now 42P07. Fixes RP-1381
  (tests/backlog/test_rp_found_rp1220.py::test_name_taken_by_every_kind).
- **Data loss:** `CREATE FOREIGN TABLE IF NOT EXISTS t` over an ordinary table
  `t` made it a foreign table. Its rows could not be read, and `DROP FOREIGN
  DATA WRAPPER ... CASCADE` dropped it. It now leaves the table as it is.
  Fixes RP-1382
  (tests/backlog/test_rp_found_rp1220.py::test_foreign_table_if_not_exists_leaves_the_table).
- `CREATE FOREIGN TABLE s.t`, and an unqualified one under another
  `search_path`, made the table in `public`. `DROP SCHEMA` now names and
  drops a schema's foreign tables. Fixes RP-1383
  (tests/backlog/test_rp_found_rp1220.py::test_foreign_table_is_made_in_its_schema).
- A role that is not a superuser could make a shell type or a base type; it
  is now 42501. Fixes RP-1384
  (tests/backlog/test_rp_found_rp1220.py::test_only_a_superuser_makes_a_base_type).
- `CREATE OR REPLACE VIEW` over a relation that is not a view is 42809 (it
  was 42P07), and `CREATE MATERIALIZED VIEW IF NOT EXISTS` over an existing
  relation answers its own tag (it was `CREATE TABLE AS`). Fixes RP-1385
  (tests/backlog/test_rp_found_rp1220.py::test_replace_view_over_another_kind_and_matview_tag).
