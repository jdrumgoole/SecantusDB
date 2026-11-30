### Rust PG server: `CREATE RULE` finds its relation first, by name, as PostgreSQL does

`DefineRule` opens the rule's relation by name (`RangeVarGetRelid`) before
anything else, outside any expression. The Rust PG server now does the
same: a missing relation is refused with no position, named as the
statement wrote it, and an ON SELECT rule's `_RETURN` name is checked where
`DefineQueryRewrite` checks it.

#### Fixed

- `create rule r as on insert to nosuch do instead nothing` is 42P01 with
  no position, not at the relation's name.
- `... on insert to public.nosuch ...` reads `relation "public.nosuch" does
  not exist`, and a schema that does not exist is 3F000 `schema "s" does
  not exist`.
- `create rule r as on select to nosuch ...` is 42P01, not the 42P17
  `view rule for "nosuch" must be named "_RETURN"`; on a table, the
  `INSTEAD SELECT` shape, the event qualification and the target list are
  checked before the name, and the name before whether the table can be
  converted.

Fixes RP-1217 (tests/backlog/test_rp_found_rp1089.py::test_create_rule_missing_relation_unpositioned)
Fixes RP-1359 (tests/backlog/test_rp_found_rp1217.py::test_rule_relation_named_as_written)
Fixes RP-1360 (tests/backlog/test_rp_found_rp1217.py::test_return_name_checked_after_relation_and_shape)
