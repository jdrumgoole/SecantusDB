### Rust PG server: DDL moves the command counter once for each step it makes

Inside a transaction block, the `cmin` of a row shows how many command ids
the statements before it consumed. PostgreSQL has no number per statement:
every catalog change uses the current command id, and
`CommandCounterIncrement` moves on only when the current one was used, so a
`CREATE TABLE` consumes one id for a table of integers, five when it needs a
toast table, eleven with a serial primary key and a text column. The server
kept a short table of measured counts and gave every other statement one.

It now keeps PostgreSQL's mechanism, a used flag on the current command id,
and replays each statement's steps in the order `DefineRelation`,
`create_toast_table`, `index_create`, `ExecuteTruncateGuts` and
`deleteOneObject` make them. A row written after the statement, and the rows
a `CREATE TABLE AS` or a materialized view writes itself, carry the `cmin`
PostgreSQL gives them.

#### Fixed

- `secantus-pg` (`command_counter.rs`): `CREATE TABLE` counts its sequences,
  inherited and own defaults and CHECKs, partition bound and key, toast
  table, each constraint's index and each FOREIGN KEY's constraint and RI
  triggers; the session's first temp relation counts its namespace.
- `CREATE TABLE AS`, `SELECT INTO` and `CREATE MATERIALIZED VIEW` no longer
  count their fill twice, and count it when the query returns no row.
- `CREATE SEQUENCE` counts two; `CREATE INDEX IF NOT EXISTS`, `CREATE
  SEQUENCE IF NOT EXISTS` and a `DROP ... IF EXISTS` that find nothing to do
  count none.
- `TRUNCATE` counts a new relfilenode for the table and its toast table and
  two steps for each index, or only the index rebuilds when the table was
  made or truncated in the same subtransaction; `RESTART IDENTITY` counts
  each sequence.
- `MERGE` is one command however many rows it writes, and its rows share
  one `cmin`.
- `DROP TABLE`, `DROP VIEW`, `DROP MATERIALIZED VIEW`, `DROP SEQUENCE` and
  `DROP INDEX` count one for each object that goes: the relation, its row
  type and array type, each default, constraint, index, trigger, owned
  sequence, the toast table and its index, and under `CASCADE` the views
  and foreign keys that depended on it.

Fixes RP-1419
(tests/backlog/test_rp_found_rp1230.py::test_ddl_takes_the_command_ids_its_steps_do,
tests/backlog/test_rp_found_rp1230.py::test_each_ddl_step_moves_the_command_counter).
Filed RP-1734: `ALTER TABLE`, `REFRESH MATERIALIZED VIEW` and `CREATE OR
REPLACE VIEW` still count a fixed number.
