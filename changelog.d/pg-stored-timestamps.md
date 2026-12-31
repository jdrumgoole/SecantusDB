### COPY, defaults, upserts and MERGE store a timestamp whole

On the PostgreSQL server, some statements stored a different timestamp from
the one they were given:

- A `timestamp` or `timestamptz` with microseconds written by `COPY`, by a
  constant column default or by `ADD COLUMN ... DEFAULT` read back correctly,
  but no comparison or key found it. A `pg_dump` restores through `COPY`, so
  this reached every restored table with such a value.
- `ON CONFLICT DO UPDATE SET ts = excluded.ts` dropped the microseconds.
- `MERGE` moved a `timestamptz` by the session's offset from UTC when the
  value came from a column, a cast or an expression.

A table loaded by an earlier release keeps what it stored. Dump it with that
release and restore it with this one; a value `MERGE` moved, or whose
microseconds an upsert dropped, has to be written again.

#### Fixed

- `secantus-pg`: `COPY` in all three formats, column defaults, `ADD COLUMN`
  with a default, `excluded` columns and `MERGE` store timestamps as `INSERT`
  does.
- `secantus-pg`: `UPDATE ... SET col = DEFAULT` stored debug text in a `bytea`
  column, and failed for timestamps, intervals, arrays, `point`, `box` and
  `pg_lsn`. `ON CONFLICT DO UPDATE` and `MERGE` now accept it for a constant
  default too.
- `secantus-pg`: a bare number before a time in an `interval` is days, so
  `'1 2:00:00'` is one day and two hours, not two hours and one second. This is
  how `intervalstyle = 'sql_standard'` prints an interval. A field given twice
  is refused (22007), as PostgreSQL refuses it.

Tests: `tests/test_rust_pg_stored_timestamps.py`.
