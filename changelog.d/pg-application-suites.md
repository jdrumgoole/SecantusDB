### PostgreSQL server: queries of LangGraph, LangChain, DBOS, Keyv, Feathers and Django

Found by running the unchanged test suites of these applications against
PostgreSQL and then against this server.

#### Fixed

- An aggregate over a subquery that joins two tables and has a `GROUP BY`, a
  `HAVING` or a `DISTINCT` and no aggregate that is read: `select count(*)
  from (select a.id from a left join b on ... group by a.id) s` counted the
  joined rows, not the groups.
- `WHERE n = abs(n)`, `WHERE t = date_trunc('day', t)` and `HAVING sum(a) =
  sum(b)`, a column or an aggregate on the left of a function of a column, were
  refused as `function abs(text) does not exist`.
- A `timestamp` or a `date` compared with a `timestamptz` is an instant of the
  session's time zone, as `timestamptz_eq_timestamp` and its kind read it. It
  was taken for UTC's, so with `TimeZone` anything else an equality found
  nothing and a range was hours off. The same in `COALESCE`, `CASE`,
  `GREATEST` and `LEAST` over the two, and between rows (`(id, at) = (1, ...)`).
- `ORDER BY v->'k'` over `jsonb` (also in a window, an aggregate's `ORDER BY`
  and a grouped query) sorts as `jsonb`, not by the value's text.
- `GROUP BY 1`, or by an output column's name, where that column is a table's
  primary key: the table's other columns may be selected, also beside a
  subquery.
- `ALTER TABLE ... ADD COLUMN ... REFERENCES ... DEFERRABLE INITIALLY DEFERRED`
  keeps its `DEFERRABLE`, so the `SET CONSTRAINTS` Django sends after each
  foreign key it adds is no longer refused.
- A trigger function that reads `OLD` or `NEW` whole where the operation
  leaves it unassigned (`TG_OP = 'UPDATE' AND OLD IS DISTINCT FROM NEW` in an
  `INSERT`, or in any statement-level trigger) gets NULL, as since PostgreSQL
  11; it failed with `column "old" does not exist`, and the write with it.
- `pg_terminate_backend($1)` with a parameter of no declared type, as pg8000
  sends one: refused as `pg_terminate_backend(text)`.
- `unnest(a, b)` over `int2vector` and `oidvector` columns, which reads an
  index's columns from `pg_index`.
- `ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY [IF EXISTS]` and `SET
  GENERATED { ALWAYS | BY DEFAULT }`.
- An indexed text column with an `OR` of a value and something that starts
  with it: `p = 'foo' or p = 'foobar'` and `p = 'foo' or p like 'foo.%'`
  answered the `foo` rows only.
- `WITH RECURSIVE` in an expression (`select (with recursive ...)`, also under
  a `CASE`, reading the outer row or not) is run instead of refused. asyncpg
  sends one for every type it does not know.
- A correlated subquery or an SQL function run for several rows of one
  statement, with a `WITH RECURSIVE` or a materialized `WITH` item in it, read
  the rows an earlier run's item had made.
- PL/pgSQL substitutes a variable for a column reference only, as
  PostgreSQL's parser hook does. A parameter that shared its name with a
  column an `INSERT` or an `UPDATE` writes, an alias, a `WITH` item, a window
  or a type made the function fail with `syntax error at or near "$1"`.
- A `UNION`, `INTERSECT` or `EXCEPT` whose first side aggregates: refused in
  the extended protocol, and `ORDER BY` did not find its columns.
- `DROP DATABASE ... WITH (FORCE)` ends the sessions on the database, as
  `TerminateOtherDBBackends` does, instead of waiting five seconds and
  refusing; and a role that does not own the database is refused (42501), with
  or without it.
- A `WITH` item's subqueries read the items before it: `with i as (insert ...
  returning 1), l as (select ... where exists (select 1 from i)) ...` was
  `relation "i" does not exist`. Of two items of one name the nearest is read.
- A FROM function over an outer row's column inside a subquery, joined to
  another item or in a derived table (`from jsonb_each_text(c->'v') join ...`),
  and one addressed by its own name where it has no alias.
- `pg_notify(...)` over a FROM list and inside an expression: one
  notification a row.
- `string_agg` over a computed `name`, `varchar` or `char(n)`.
- A literal or a parameter longer than 63 bytes compared with a `name` column
  is cut as `namein` cuts it, so a table with a long name is found again; a
  binary one is refused (42622).
- A `char(n)` array sent as a parameter of no declared type, as psycopg sends
  a list of strings, keeps its elements' trailing blanks when it is read as
  `bpchar[]`; so do an untyped literal beside a `char(n)` in `ARRAY[...]` and
  an array literal with bounds of its own.
- `COMMENT` and `CREATE INDEX` from several sessions at once on one table no
  longer fail with a duplicate key in `__sql_relstats__`.
- `pg_stat_activity` shows what a session waits for when it is idle
  (`Client`, `ClientRead`) or in `pg_sleep` (`Timeout`, `PgSleep`).
- A session with `statement_timeout` set no longer fails every statement once
  it has been idle that long. The timer of its last statement ran on, and the
  next `Parse` was answered 57014, then every one after it. It now starts with
  a statement's first message and stops when the statement ends; the one a
  `COPY FROM STDIN` began with goes on while it waits for data.
