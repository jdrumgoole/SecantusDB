### Rust PG server: statements look up the relations they name when they run

A handful of statements took a relation's name on trust and answered
their command tag for one that does not exist. Each now looks it up as
PostgreSQL 15.20 does, with its error, its message and its position.

#### Fixed

- `ALTER SEQUENCE` / `CREATE SEQUENCE ... OWNED BY t.c` open `t`
  (`process_owned_by`): a missing table is 42P01, a relation of another
  kind 42809, a missing column 42703, all without a position.
- `GRANT ... ON SEQUENCE s` refuses a missing name (42P01) and a relation
  that is not a sequence (42809).
- `COMMENT ON TRIGGER g ON t` refuses a missing table (42P01) and a
  missing trigger (42704).
- `CREATE POLICY` and `ALTER POLICY` analyse their USING and WITH CHECK
  expressions against the table: a missing relation, column or function
  is refused, with no position, as PostgreSQL's query-text-less parse
  state reports it. Subqueries are planned, never run.
- A `'name'::regclass` literal in an index or statistics key, a trigger's
  WHEN, a publication's WHERE or COPY FROM's WHERE is looked up as the
  statement is analysed: 42P01 at the literal, even over an empty table.

Fixes RP-1667 (tests/backlog/test_rp_found_rp1363.py::test_missing_relation_refused)
