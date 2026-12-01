### `CREATE RULE` refuses a system catalog

`secantusd-pg` stored a rule on `pg_class` or any other system catalog.
It now refuses one where PostgreSQL does: after the rule's actions are
analysed, and before its shape and name are checked.

#### Fixed

- `CREATE RULE` on a system catalog is 42501 `permission denied: "pg_class"
  is a system catalog`, unless `allow_system_table_mods` is on. A system
  view is not a system catalog, as in PostgreSQL. A rule on a system
  relation is now analysed, so an action using OLD in an ON INSERT rule is
  refused first, and `public.pg_class` is a relation that does not exist.
  Fixes RP-1362
  (`tests/backlog/test_rp_found_rp1217.py::test_rule_on_system_catalog_refused`,
  `test_rule_on_system_catalog_with_mods_allowed`).
- `CREATE RULE` on a sequence or a foreign table, which stored the rule, is
  42809 `relation "s" cannot have rules`; on an index or a composite type it
  is 42809 `"i" is an index` / `"c" is a composite type`, not 42P01. Fixes
  RP-1653
  (`tests/backlog/test_rp_found_rp1362.py::test_create_rule_on_a_relation_that_takes_none`).
- `ALTER RULE ... RENAME` checks its relation before its rule (a missing
  one, one that takes no rules, a system catalog), and the old name before
  the new. Fixes RP-1654
  (`tests/backlog/test_rp_found_rp1362.py::test_alter_rule_checks_its_relation_first`).
- Files RP-1655 (DDL does not check the table's owner), RP-1656, RP-1657,
  RP-1658 and RP-1659.
