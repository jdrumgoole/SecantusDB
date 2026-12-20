### `DROP TRIGGER / RULE / POLICY IF EXISTS` notices name the table as written

The Rust PostgreSQL server's skip notice for a missing trigger, rule or
policy now names the table as the statement wrote it, schema included, as
PostgreSQL's `NameListToString` does; so does the notice for a missing
table.

#### Fixed

- `drop trigger if exists zz on s.w` sends `trigger "zz" for relation
  "s.w" does not exist, skipping` (and the same for `DROP RULE` and
  `DROP POLICY`), and `... on pg_catalog.nosuch` sends `relation
  "pg_catalog.nosuch" does not exist, skipping`.

Fixes RP-1666 (tests/backlog/test_rp_found_rp1363.py::test_drop_if_exists_notice_names_the_table_as_written)
