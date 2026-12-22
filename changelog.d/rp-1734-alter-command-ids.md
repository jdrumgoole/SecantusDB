### ALTER TABLE, REFRESH MATERIALIZED VIEW and CREATE OR REPLACE VIEW take the command ids their steps do

The Rust PostgreSQL server now moves the command counter for these
statements as PostgreSQL 15 does, so the `cmin` of a row written after one
in the same block matches: ALTER TABLE replays each subcommand's catalog
changes (`ATRewriteCatalogs`), the toast table it makes, and a rewrite with
the indexes it rebuilds; REFRESH counts its heap swap, toast table and
indexes; CREATE OR REPLACE VIEW counts the columns it adds.

#### Fixed

- `ALTER TABLE ... ADD COLUMN ... GENERATED ALWAYS AS (...) STORED` and
  `... GENERATED ... AS IDENTITY` no longer drop the generation: the column
  is computed (or numbered) for the rows already there and kept generated
  (or identity) for later writes. An identity with sequence options is
  refused by name (0A000) rather than ignored.
- Fixes RP-1734 (tests/backlog/test_rp_found_rp1230.py::test_alter_and_refresh_take_the_command_ids_their_steps_do)
