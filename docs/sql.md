# SQL / PostgreSQL interface

`secantusd-pg` (beta) is SecantusDB's PostgreSQL server, written in Rust. It
speaks the PostgreSQL wire protocol on a TCP socket, parses SQL with
PostgreSQL's own grammar and is held to **PostgreSQL 15**: it reports
`server_version` 15.19, and `psql`, `pg_dump`, psycopg, SQLAlchemy, JDBC and
pgx connect to it as they would to `postgres`. This page is the reference for
the SQL it runs. The command line, databases, logins, TLS, settings and the
Rust embedding API are in [The PostgreSQL server](postgres-server.md).

Every statement, result and error on this page was run against
`secantusd-pg` 0.1.0-beta.21. Where the server does not implement something
it says so by name with SQLSTATE `0A000`; those refusals are collected under
[Not supported](#not-supported).

## Quickstart

```bash
secantusd-pg ./pg-data 127.0.0.1:5432
# prints: secantusd-pg listening on 127.0.0.1:5432 storage=./pg-data
psql "postgresql://postgres@127.0.0.1:5432/postgres"
```

```sql
CREATE TABLE users (id int PRIMARY KEY, name text NOT NULL, joined date DEFAULT current_date);
INSERT INTO users (id, name) VALUES (1, 'Ann'), (2, 'Bob');
SELECT name FROM users WHERE id = 1;          -- Ann
```

```python
import psycopg

with psycopg.connect("postgresql://postgres@127.0.0.1:5432/postgres", autocommit=True) as conn:
    print(conn.execute("SELECT name FROM users WHERE id = %s", (1,)).fetchone())  # ('Ann',)
```

The default login is user `postgres` with no password, and a new store has
the databases `postgres`, `template0` and `template1`. Connecting to any
other database name fails with `FATAL: database "shop" does not exist`
(SQLSTATE `3D000`) until `CREATE DATABASE shop` has been run. Without
arguments the server listens on `127.0.0.1:25434`.

## At a glance

| Area | Status | Notes |
| --- | --- | --- |
| Queries: joins, subqueries, CTEs, window functions, grouping sets, set operations, `LATERAL` | Supported | [Queries](#queries) |
| `INSERT` / `UPDATE` / `DELETE` / `MERGE`, `ON CONFLICT`, `RETURNING` | Supported | [Data changes](#data-changes) |
| Data types | Supported | Core scalar types, arrays, ranges and multiranges, JSON, enums, domains, composites, network, bit, geometric, text search, XML. See [Data types](#data-types) |
| Tables, schemas, databases, views, materialized views, sequences | Supported | Some `ALTER TABLE` actions are refused |
| Constraints | Supported | Primary key, unique, not null, check, foreign key, exclusion, deferrable |
| Indexes | Partial | All six access methods are accepted; see [Indexes](#indexes) for which plans used them |
| Partitioning | Supported | Range, list, hash, default partition, sub-partitioning, attach / detach |
| Transactions | Supported | Savepoints, all four isolation levels, serializable snapshot isolation, two-phase commit |
| Functions, procedures, `DO`, triggers, event triggers, rules | Partial | `LANGUAGE sql`, `plpgsql` and `internal`; some PL/pgSQL forms are refused |
| Roles, `GRANT` / `REVOKE`, row-level security | Partial | Data access is enforced; ownership checks on DDL are not. See [Security](#security) |
| `COPY` | Partial | `STDIN` / `STDOUT` in text, CSV and binary; no server-side files |
| Cursors, `LISTEN` / `NOTIFY`, advisory locks, prepared statements | Supported | |
| Full-text search | Supported | |
| `EXPLAIN` | Partial | Plan shape and all four formats; cost figures print as zero |
| `pg_catalog`, `information_schema` | Supported | `psql` backslash commands and `pg_dump` work |
| Extensions | Partial | `plpgsql`, `hstore`, `citext`, `pgcrypto`, `pg_trgm`, `btree_gin`, `btree_gist`, `postgis`; see [Extensions](#extensions) |
| Foreign data wrappers, publications, subscriptions | Catalog only | The objects are created and listed; no data moves |
| Streaming replication, hot standby, logical decoding | Not supported | Single-node by design |

## Data types

| Family | Types | Notes |
| --- | --- | --- |
| Integer | `smallint`, `integer`, `bigint`, `smallserial`, `serial`, `bigserial` | Overflow is `22003` (`integer out of range`) |
| Exact numeric | `numeric(p,s)`, `decimal`, `money` | `0.1::numeric + 0.2::numeric` is `0.3`; `'NaN'::numeric` |
| Floating point | `real`, `double precision` | `'Infinity'::float8` |
| Character | `text`, `varchar(n)`, `char(n)`, `name`, `"char"` | A value too long for `char(n)` or `varchar(n)` is `22001`; `char(n)` is blank-padded |
| Binary | `bytea` | Hex and escape output (`bytea_output`) |
| Boolean | `boolean` | |
| Date and time | `date`, `time`, `timetz`, `timestamp`, `timestamptz`, `interval` | Microsecond precision, `infinity`, time zones by name |
| UUID | `uuid` | |
| JSON | `json`, `jsonb`, `jsonpath` | |
| Arrays | any type with `[]` | Multi-dimensional, slices, custom lower bounds |
| Ranges | `int4range`, `int8range`, `numrange`, `daterange`, `tsrange`, `tstzrange`, their multiranges, `CREATE TYPE ... AS RANGE` | |
| User-defined | `CREATE TYPE ... AS ENUM`, composite `CREATE TYPE ... AS (...)`, `CREATE DOMAIN` | |
| Network | `inet`, `cidr`, `macaddr`, `macaddr8` | |
| Bit string | `bit(n)`, `varbit` | |
| Geometric | `point`, `line`, `lseg`, `box`, `path`, `polygon`, `circle` | |
| Text search | `tsvector`, `tsquery` | |
| XML | `xml` | `XMLTABLE` is refused |
| Identifiers | `oid`, `regclass`, `regtype`, `regproc`, `regprocedure`, `regoperator`, `regnamespace`, `regrole`, `regconfig`, `tid`, `xid`, `xid8`, `pg_lsn`, `pg_snapshot` | |
| From extensions | `hstore`, `citext`, `geometry` | After `CREATE EXTENSION` |

Not available: `ltree`, `geography`, and any type from an extension the
server does not carry (see [Extensions](#extensions)).

Input is checked as PostgreSQL checks it, with the same SQLSTATEs:

```sql
SELECT 'abc'::int;          -- 22P02 invalid input syntax for type integer: "abc"
SELECT '2026-02-30'::date;  -- 22008 date/time field value out of range: "2026-02-30"
SELECT 32768::smallint;     -- 22003 smallint out of range
SELECT 'not-a-uuid'::uuid;  -- 22P02 invalid input syntax for type uuid: "not-a-uuid"
SELECT 1 / 0;               -- 22012 division by zero
```

### Character types

```sql
CREATE TABLE ch (c char(3), v varchar(3));
INSERT INTO ch VALUES ('abcd', 'a');   -- 22001 value too long for type character(3)
INSERT INTO ch VALUES ('a', 'abcd');   -- 22001 value too long for type character varying(3)
SELECT 'abc'::varchar(2);              -- ab   (an explicit cast truncates)
SELECT 'ab'::char(4) = 'ab';           -- true (trailing blanks do not count)
```

### Dates, times and intervals

```sql
SELECT '2026-03-04 12:34:56.123456+02'::timestamptz;
SELECT date '2026-03-04' + 7, date '2026-03-04' - date '2026-01-01';        -- 2026-03-11, 62
SELECT date '2026-01-31' + interval '1 month';                              -- 2026-02-28 00:00:00
SELECT timestamptz '2026-03-04 12:00+00' AT TIME ZONE 'America/New_York';   -- 2026-03-04 07:00:00
SELECT date_trunc('month', timestamp '2026-03-04 12:00');
SELECT extract(epoch FROM timestamptz '2026-03-04 00:00:00+00');            -- 1772582400.000000
SELECT to_char(timestamp '2026-03-04 12:34:56', 'YYYY-MM-DD"T"HH24:MI:SS'); -- 2026-03-04T12:34:56
SELECT date_bin('15 minutes', timestamp '2026-03-04 12:34', timestamp '2000-01-01');
```

`SET timezone`, `SET datestyle` and `SET intervalstyle` work, and
`pg_timezone_names` lists the zones.

### Arrays

```sql
SELECT ARRAY[1,2,3], '{1,2,3}'::int[], ARRAY[[1,2],[3,4]];
SELECT (ARRAY[10,20,30])[2], (ARRAY[10,20,30])[2:3];       -- 20, {20,30}
SELECT ARRAY[1,2] || 3, ARRAY[1,2] @> ARRAY[1], ARRAY[1,2] && ARRAY[2,3];
SELECT 1 = ANY (ARRAY[1,2]), 3 > ALL (ARRAY[1,2]);
SELECT * FROM unnest(ARRAY['a','b']) WITH ORDINALITY AS t(v, i);
SELECT array_agg(x ORDER BY x DESC) FROM generate_series(1,3) x;   -- {3,2,1}
```

```sql
CREATE TABLE arr (id int PRIMARY KEY, tags text[]);
INSERT INTO arr VALUES (1, '{a,b}');
UPDATE arr SET tags[2] = 'z' WHERE id = 1 RETURNING tags;   -- {a,z}
SELECT id FROM arr WHERE 'a' = ANY (tags);
```

Functions: `array_length`, `array_dims`, `array_ndims`, `array_lower`,
`array_upper`, `cardinality`, `array_append`, `array_prepend`, `array_cat`,
`array_remove`, `array_replace`, `array_position`, `array_positions`,
`array_to_string`, `string_to_array`, `array_fill`, `trim_array`, `unnest`,
`generate_subscripts`, `array_agg`, `ARRAY(subquery)`.

`= ANY (array)` and the other comparison operators work with `ANY` / `ALL`.
`LIKE ANY (array)` and `~ ANY (array)` fail with `42883` (`operator does not
exist: text ~~ text`).

### Ranges and multiranges

```sql
SELECT int4range(1,5) @> 3, int4range(1,5) && int4range(4,9), int4range(1,5) * int4range(4,9);
SELECT lower(int4range(1,5)), upper(int4range(1,5)), isempty(int4range(1,1));
SELECT '{[1,3),[5,8)}'::int4multirange @> 6;
SELECT range_agg(r), range_intersect_agg(r) FROM (VALUES (int4range(1,5)), (int4range(3,8))) v(r);
                                                            -- {[1,8)}, [3,5)
CREATE TYPE floatrange AS RANGE (subtype = float8, subtype_diff = float8mi);
```

Operators `@>`, `<@`, `&&`, `<<`, `>>`, `&<`, `&>`, `-|-`, `+`, `*`, `-`
work on ranges and multiranges.

### Enums, domains and composite types

```sql
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
ALTER TYPE mood ADD VALUE 'ecstatic' AFTER 'happy';
ALTER TYPE mood RENAME VALUE 'sad' TO 'down';
SELECT enum_range(NULL::mood);                 -- {down,ok,happy,ecstatic}
SELECT 'bogus'::mood;                          -- 22P02 invalid input value for enum mood: "bogus"

CREATE DOMAIN posint AS int CHECK (VALUE > 0) NOT NULL;
SELECT 0::posint;      -- 23514 value for domain posint violates check constraint "posint_check"
SELECT NULL::posint;   -- 23502 domain posint does not allow null values

CREATE TYPE addr AS (street text, zip int);
CREATE TABLE people (id int PRIMARY KEY, home addr);
INSERT INTO people VALUES (1, ROW('Main St', 12345));
SELECT (home).street, (home).* FROM people;
UPDATE people SET home.zip = 99 WHERE id = 1;
ALTER TYPE addr ADD ATTRIBUTE country text;
```

`ALTER DOMAIN ... ADD CONSTRAINT / DROP CONSTRAINT / SET DEFAULT / SET NOT
NULL / RENAME` and `ALTER TYPE ... RENAME / RENAME ATTRIBUTE / OWNER TO`
work. `DROP TYPE` of a type in use is `2BP01` unless `CASCADE` is given.

### Sequences, serial and identity columns

```sql
CREATE SEQUENCE s1 START 10 INCREMENT 5 MINVALUE 0 MAXVALUE 100 CYCLE;
SELECT nextval('s1');
SELECT currval('s1'), lastval();
SELECT setval('s1', 50);
ALTER SEQUENCE s1 RESTART WITH 1 INCREMENT BY 1 NO CYCLE;

CREATE TABLE ids (
    a serial PRIMARY KEY,
    d int GENERATED ALWAYS AS IDENTITY,
    e int GENERATED BY DEFAULT AS IDENTITY (START WITH 100),
    t text);
INSERT INTO ids (t) VALUES ('x') RETURNING *;                    -- 1, 1, 100, x
INSERT INTO ids (d, t) VALUES (5, 'z');                          -- 428C9
INSERT INTO ids (d, t) OVERRIDING SYSTEM VALUE VALUES (5, 'z');
SELECT pg_get_serial_sequence('ids', 'a');                       -- public.ids_a_seq
```

`ALTER TABLE ... ALTER COLUMN ... ADD GENERATED ... AS IDENTITY` works. The
other identity actions (`RESTART`, `SET GENERATED`, `DROP IDENTITY`) are
refused with `0A000`.

### Generated columns

```sql
CREATE TABLE gen (w numeric, h numeric, area numeric GENERATED ALWAYS AS (w * h) STORED);
INSERT INTO gen (w, h) VALUES (2, 3) RETURNING area;   -- 6
UPDATE gen SET w = 10 RETURNING area;                  -- 30
INSERT INTO gen (w, h, area) VALUES (2, 3, 7);         -- 428C9 cannot insert a non-DEFAULT value
```

Stored generated columns only, as in PostgreSQL 15.

## Tables and other objects

```sql
CREATE SCHEMA app;
CREATE TABLE app.customers (
    id      bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    email   text NOT NULL UNIQUE,
    name    text,
    created timestamptz NOT NULL DEFAULT now(),
    meta    jsonb DEFAULT '{}');
CREATE TABLE app.orders (
    id          serial PRIMARY KEY,
    customer_id bigint NOT NULL REFERENCES app.customers (id) ON DELETE CASCADE,
    total       numeric(12,2) CHECK (total >= 0),
    status      text DEFAULT 'new',
    CONSTRAINT status_ok CHECK (status IN ('new', 'paid', 'shipped')));
```

| Statement | Forms that ran |
| --- | --- |
| `CREATE TABLE` | `IF NOT EXISTS`, `TEMP` with `ON COMMIT DROP / DELETE ROWS / PRESERVE ROWS`, `UNLOGGED`, `(LIKE t INCLUDING ALL)`, `INHERITS (parent)`, `OF composite_type`, `PARTITION BY`, `WITH (fillfactor = n)`, `TABLESPACE pg_default` |
| `CREATE TABLE AS`, `SELECT ... INTO` | Also `WITH NO DATA` |
| `ALTER TABLE` | `ADD / DROP COLUMN [IF (NOT) EXISTS]`, `ALTER COLUMN ... TYPE [USING]`, `SET / DROP DEFAULT`, `SET / DROP NOT NULL`, `SET STATISTICS`, `SET STORAGE`, `ADD GENERATED ... AS IDENTITY`, `ADD / DROP / VALIDATE / RENAME CONSTRAINT`, `RENAME [COLUMN]`, `SET SCHEMA`, `OWNER TO`, `SET (...)`, `SET LOGGED / UNLOGGED`, `CLUSTER ON`, `ENABLE / DISABLE TRIGGER`, `ENABLE / DISABLE / FORCE ROW LEVEL SECURITY`, `ATTACH / DETACH PARTITION`; several actions in one statement |
| `DROP TABLE`, `TRUNCATE` | `IF EXISTS`, `CASCADE`, several tables, `RESTART IDENTITY` |
| `CREATE SCHEMA`, `ALTER SCHEMA`, `DROP SCHEMA` | `IF NOT EXISTS`, `AUTHORIZATION`, `RENAME`, `OWNER TO`, `CASCADE` |
| `CREATE DATABASE`, `ALTER DATABASE ... RENAME`, `DROP DATABASE` | `OWNER`, `ENCODING`, `TEMPLATE`. Each database has its own tables; a three-part name into another database is `0A000`, as on PostgreSQL |
| `CREATE VIEW` | `OR REPLACE`, `WITH CHECK OPTION` (a violating row is `44000`), `WITH (security_barrier, security_invoker)`; simple views accept `INSERT`, `UPDATE` and `DELETE` |
| `CREATE MATERIALIZED VIEW` | `WITH NO DATA`, `REFRESH [CONCURRENTLY]`, indexes on it |
| `CREATE SEQUENCE`, `ALTER SEQUENCE`, `DROP SEQUENCE` | |
| `CREATE TYPE`, `CREATE DOMAIN` | Enum, composite, range, shell |
| `CREATE COLLATION` | ICU collations, including nondeterministic ones; `COLLATE` on columns, expressions and indexes |
| `CREATE AGGREGATE`, `CREATE OPERATOR`, `CREATE OPERATOR CLASS`, `CREATE CAST` | Over existing functions |
| `CREATE STATISTICS` | `ndistinct`, `dependencies`, `mcv`; listed in `pg_statistic_ext` |
| `COMMENT ON` | Tables, columns, constraints, indexes, functions, schemas, databases, views, roles, extensions |
| `ANALYZE`, `VACUUM`, `REINDEX`, `CLUSTER`, `CHECKPOINT`, `DISCARD` | `ANALYZE` fills `pg_stats` |
| `ALTER SYSTEM` | `SET` and `RESET`, in force after `SELECT pg_reload_conf()` |

DDL is transactional: `CREATE TABLE`, `DROP TABLE` and `TRUNCATE` inside a
transaction are undone by `ROLLBACK`.

A dependent object blocks a drop with PostgreSQL's message:

```text
ERROR:  cannot drop table app.customers because other objects depend on it     (2BP01)
DETAIL:  constraint orders_customer_id_fkey on table app.orders depends on table app.customers
HINT:  Use DROP ... CASCADE to drop the dependent objects too.
```

### Constraints

| Constraint | Violation |
| --- | --- |
| `PRIMARY KEY`, `UNIQUE`, `UNIQUE NULLS NOT DISTINCT` | `23505` `duplicate key value violates unique constraint "c1_pkey"`, with `Key (id)=(1) already exists.` |
| `NOT NULL` | `23502` `null value in column "n" of relation "c1" violates not-null constraint` |
| `CHECK` | `23514` `new row for relation "c1" violates check constraint "c1_k_check"` |
| `FOREIGN KEY` | `23503`; `ON DELETE` / `ON UPDATE` `CASCADE`, `RESTRICT`, `SET NULL`, `SET DEFAULT`, `NO ACTION`; multi-column keys; `MATCH FULL` |
| `EXCLUDE USING gist (...)` | `23P01` `conflicting key value violates exclusion constraint` |
| `DEFERRABLE`, `INITIALLY DEFERRED`, `SET CONSTRAINTS` | Checked at `COMMIT` |
| Domain `CHECK` / `NOT NULL` | `23514` / `23502` |

```sql
CREATE EXTENSION btree_gist;
CREATE TABLE booking (room int, during tsrange, EXCLUDE USING gist (room WITH =, during WITH &&));
INSERT INTO booking VALUES (1, '[2026-01-01 10:00, 2026-01-01 11:00)');
INSERT INTO booking VALUES (1, '[2026-01-01 10:30, 2026-01-01 11:30)');   -- 23P01

CREATE TABLE node (id int PRIMARY KEY, parent int REFERENCES node DEFERRABLE INITIALLY DEFERRED);
BEGIN;
INSERT INTO node VALUES (1, 2);   -- parent 2 does not exist yet
INSERT INTO node VALUES (2, NULL);
COMMIT;                           -- checked here
```

An exclusion constraint over an expression (`EXCLUDE USING gist
(int4range(a, b) WITH &&)`) is refused with `0A000`.

### Partitioning

```sql
CREATE TABLE m (id int, ts date NOT NULL, region text) PARTITION BY RANGE (ts);
CREATE TABLE m_2025 PARTITION OF m FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
CREATE TABLE m_2026 PARTITION OF m FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
CREATE TABLE m_def  PARTITION OF m DEFAULT;
INSERT INTO m VALUES (1, '2025-06-01', 'eu'), (2, '2026-06-01', 'us'), (3, '2030-01-01', 'eu');
SELECT tableoid::regclass, id FROM m ORDER BY id;   -- m_2025, m_2026, m_def
```

Range, list (`FOR VALUES IN`) and hash (`WITH (MODULUS, REMAINDER)`)
partitioning work, as do multi-column and expression keys, sub-partitioning,
a primary key and indexes on the partitioned table, and `ALTER TABLE ...
ATTACH PARTITION` / `DETACH PARTITION`. A row that fits no partition is
`23514` (`no partition of relation "l" found for row`). `DETACH PARTITION
... CONCURRENTLY` and `pg_partition_tree()` are refused with `0A000`.

Table inheritance (`INHERITS`) works at `CREATE TABLE`, and `SELECT ... FROM
ONLY parent` excludes the children. `ALTER TABLE ... INHERIT / NO INHERIT`
is refused.

## Data changes

```sql
INSERT INTO dept (id, name) VALUES (4, 'x') RETURNING id, name;
INSERT INTO dept SELECT g, 'd' || g FROM generate_series(10, 12) g;

-- upsert
INSERT INTO dept VALUES (4, 'dup') ON CONFLICT DO NOTHING;
INSERT INTO dept VALUES (4, 'upd')
    ON CONFLICT (id) DO UPDATE SET name = excluded.name || '!' WHERE dept.name <> 'eng'
    RETURNING *;
INSERT INTO dept VALUES (4, 'c') ON CONFLICT ON CONSTRAINT dept_pkey DO UPDATE SET name = 'byname';

UPDATE emp SET salary = salary * 1.1 WHERE dept_id = 1 RETURNING id, salary;
UPDATE emp e SET salary = e.salary + 1 FROM dept d WHERE d.id = e.dept_id AND d.name = 'ops';
UPDATE emp SET (salary, hired) = (50, '2025-01-01') WHERE id = 5;
UPDATE emp SET salary = (SELECT max(salary) FROM emp) WHERE id = 5;
DELETE FROM dept WHERE id >= 10 RETURNING id;
DELETE FROM emp e USING dept d WHERE d.id = e.dept_id AND d.name = 'closed';

-- data-modifying CTE
WITH gone AS (DELETE FROM dept WHERE id = 4 RETURNING *)
INSERT INTO dept SELECT id + 100, name FROM gone RETURNING *;
```

`MERGE` runs with `WHEN MATCHED [AND ...] THEN UPDATE / DELETE` and `WHEN NOT
MATCHED THEN INSERT / DO NOTHING`:

```sql
MERGE INTO stock s
USING (VALUES ('a', 3), ('b', 0), ('c', 7)) AS d(sku, qty) ON s.sku = d.sku
WHEN MATCHED AND d.qty = 0 THEN DELETE
WHEN MATCHED THEN UPDATE SET qty = s.qty + d.qty
WHEN NOT MATCHED THEN INSERT VALUES (d.sku, d.qty);      -- MERGE 3
```

`UPDATE` / `DELETE ... WHERE CURRENT OF cursor` work. The system columns
`xmin`, `xmax`, `cmin`, `cmax`, `ctid` and `tableoid` can be selected;
`tableoid` in a `RETURNING` list is not resolved (`42703`).

## Queries

```sql
SELECT name, salary FROM emp
WHERE salary BETWEEN 50 AND 90 AND name LIKE '%b%' OR name ILIKE 'A%'
ORDER BY salary DESC NULLS LAST, name
LIMIT 2 OFFSET 0;

SELECT DISTINCT ON (dept_id) dept_id, name, salary FROM emp ORDER BY dept_id, salary DESC;
SELECT name FROM emp ORDER BY salary DESC FETCH FIRST 2 ROWS WITH TIES;
SELECT * FROM emp TABLESAMPLE BERNOULLI (50) REPEATABLE (1);
TABLE dept;
VALUES (1, 'a'), (2, 'b') ORDER BY 1 DESC;
```

| Feature | Forms that ran |
| --- | --- |
| Joins | `INNER`, `LEFT`, `RIGHT`, `FULL OUTER`, `CROSS`, `NATURAL`, `USING`, self-joins, comma joins |
| `LATERAL` | Subqueries and set-returning functions, `LEFT JOIN LATERAL ... ON true` |
| Subqueries | Scalar, correlated, `EXISTS`, `IN`, `NOT IN`, `ANY` / `SOME` / `ALL`, row comparisons `(a, b) IN (SELECT ...)`, derived tables |
| Set operations | `UNION`, `INTERSECT`, `EXCEPT`, each with `ALL`; parenthesized and chained; trailing `ORDER BY` / `LIMIT` |
| CTEs | `WITH`, `WITH RECURSIVE` (`UNION` and `UNION ALL`), `SEARCH DEPTH FIRST`, `CYCLE`, `MATERIALIZED` / `NOT MATERIALIZED`, data-modifying CTEs |
| Grouping | `GROUP BY` by expression or position, `HAVING`, `ROLLUP`, `CUBE`, `GROUPING SETS`, `GROUPING()`, `GROUP BY DISTINCT` |
| Aggregates | `FILTER (WHERE ...)`, `DISTINCT`, `ORDER BY` inside the call, ordered-set `WITHIN GROUP`, hypothetical-set |
| Window functions | `OVER (PARTITION BY ... ORDER BY ...)`, named `WINDOW`, frames in `ROWS`, `RANGE` and `GROUPS` with `PRECEDING` / `FOLLOWING` / `EXCLUDE`, aggregates over windows with `FILTER` |
| Row locking | `FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `OF table`, `NOWAIT`, `SKIP LOCKED` |
| Set-returning functions | `generate_series` (integers and timestamps), `unnest` (several arrays), `ROWS FROM (...)`, `WITH ORDINALITY`, `regexp_matches`, `regexp_split_to_table`, `string_to_table`, `generate_subscripts`, `jsonb_each`, `jsonb_array_elements`, `jsonb_to_recordset` |
| Conditionals | `CASE`, `COALESCE`, `NULLIF`, `GREATEST`, `LEAST`, `IS [NOT] DISTINCT FROM`, `IS [NOT] NULL / TRUE / FALSE` |

```sql
-- top earner per department
SELECT d.name, x.*
FROM dept d
LEFT JOIN LATERAL (
    SELECT name, salary FROM emp e WHERE e.dept_id = d.id ORDER BY salary DESC LIMIT 1
) x ON true;

-- recursive walk of a hierarchy
WITH RECURSIVE chain AS (
    SELECT id, name, manager_id, 1 AS depth, ARRAY[id] AS path FROM emp WHERE manager_id IS NULL
    UNION ALL
    SELECT e.id, e.name, e.manager_id, c.depth + 1, c.path || e.id
    FROM emp e JOIN chain c ON e.manager_id = c.id
)
SELECT name, depth, path FROM chain ORDER BY path;

-- window functions
SELECT name, dept_id, salary,
       row_number() OVER w, rank() OVER w, lag(salary) OVER w,
       sum(salary) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)
FROM emp
WINDOW w AS (PARTITION BY dept_id ORDER BY salary DESC);

-- grouping sets
SELECT dept_id, manager_id, count(*) FROM emp
GROUP BY GROUPING SETS ((dept_id), (manager_id), ());

-- ordered-set aggregates
SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY salary), mode() WITHIN GROUP (ORDER BY salary)
FROM emp;
```

A select-list column that is neither grouped nor aggregated is `42803`, an
unknown table `42P01`, an unknown column `42703`, an unknown function
`42883`, and a syntax error `42601` with PostgreSQL's `LINE 1:` position.

## Functions and operators

`pg_proc` on a new database lists 3,244 entries (3,081 functions, 148
aggregates, 15 window functions), `pg_operator` 799 operators and `pg_cast`
229 casts, with PostgreSQL's names and OIDs. A function that is listed but
not implemented answers `0A000` (`function timeofday() is not supported
yet`); a name PostgreSQL 15 does not have answers `42883`.

The functions below were each called while this page was written.

| Family | Verified |
| --- | --- |
| Comparison and logic | `=`, `<>`, `!=`, `<`, `<=`, `>`, `>=`, `BETWEEN [SYMMETRIC]`, `IN`, `AND` / `OR` / `NOT`, row comparison, `num_nulls`, `num_nonnulls` |
| Math | `abs`, `ceil`, `floor`, `round`, `trunc`, `mod`, `div`, `power`, `sqrt`, `cbrt`, `exp`, `ln`, `log`, `log10`, `sign`, `gcd`, `lcm`, `factorial`, `width_bucket`, `pi`, `degrees`, `radians`, `sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2`, `sinh`, `cosh`, `tanh`, `sind`, `scale`, `min_scale`, `trim_scale`, `random`, `setseed`; operators `+ - * / % ^`, bitwise `& # ~ << >>` |
| String | `length`, `char_length`, `octet_length`, `bit_length`, `upper`, `lower`, `initcap`, `concat`, `concat_ws`, `substring`, `substr`, `left`, `right`, `position`, `strpos`, `overlay`, `trim`, `ltrim`, `rtrim`, `btrim`, `lpad`, `rpad`, `repeat`, `reverse`, `replace`, `translate`, `split_part`, `ascii`, `chr`, `starts_with`, `format`, `quote_ident`, `quote_literal`, `quote_nullable`, `parse_ident`, `string_to_array`, `string_to_table`, `to_hex`, `unistr`, `normalize` |
| Pattern matching | `LIKE`, `ILIKE`, `SIMILAR TO`, `~`, `~*`, `!~`, `!~*`, `regexp_replace`, `regexp_match`, `regexp_matches`, `regexp_split_to_array`, `regexp_split_to_table`, `regexp_count`, `regexp_instr`, `regexp_like`, `regexp_substr` |
| Binary and hashing | `encode`, `decode`, `convert_from`, `convert_to`, `get_byte`, `set_byte`, `md5`, `sha224`, `sha256`, `sha384`, `sha512` |
| Formatting | `to_char` (numbers, dates, intervals), `to_number`, `to_date`, `to_timestamp` |
| Date and time | `now`, `current_date`, `current_time`, `current_timestamp`, `localtime`, `localtimestamp`, `clock_timestamp`, `statement_timestamp`, `transaction_timestamp`, `extract`, `date_part`, `date_trunc`, `date_bin`, `age`, `make_date`, `make_time`, `make_timestamp`, `make_timestamptz`, `make_interval`, `justify_days`, `justify_hours`, `justify_interval`, `isfinite`, `timezone`, `AT TIME ZONE`, `OVERLAPS`, `pg_sleep` |
| Aggregates | `count`, `sum`, `avg`, `min`, `max`, `string_agg`, `array_agg`, `bool_and`, `bool_or`, `every`, `bit_and`, `bit_or`, `bit_xor`, `stddev`, `stddev_samp`, `variance`, `var_pop`, `corr`, `covar_pop`, `regr_slope`, `percentile_cont`, `percentile_disc`, `mode`, `rank` / `dense_rank` / `percent_rank` / `cume_dist` as hypothetical-set, `json_agg`, `jsonb_agg`, `json_object_agg`, `jsonb_object_agg`, `xmlagg`, `range_agg`, `range_intersect_agg` |
| Window | `row_number`, `rank`, `dense_rank`, `percent_rank`, `cume_dist`, `ntile`, `lag`, `lead`, `first_value`, `last_value`, `nth_value` |
| Network | `host`, `network`, `netmask`, `broadcast`, `masklen`, `family`, `inet_merge`, `trunc(macaddr)`, `<<`, `inet + int` |
| Bit string | `&`, `#`, `~`, `<<`, concatenation, `bit_length`, `get_bit`, `bit_count`, casts to and from `int` |
| Geometric | `point`, `box`, `circle`, `lseg`, `line`, `<->`, `@>`, `&&`, `area`, `center`, `npoints`, `length` |
| XML | `xmlelement`, `xmlattributes`, `xmlforest`, `xmlconcat`, `xmlcomment`, `xmlpi`, `xmlparse`, `xmlserialize`, `xmlagg`, `xpath`, `xpath_exists`, `xmlexists`, `xml_is_well_formed`, `IS DOCUMENT`, `query_to_xml`, `table_to_xml` |
| Session and system | `current_user`, `session_user`, `current_database`, `current_schema`, `current_schemas`, `version`, `current_setting`, `set_config`, `pg_typeof`, `pg_backend_pid`, `pg_postmaster_start_time`, `pg_conf_load_time`, `pg_is_in_recovery`, `pg_current_wal_lsn`, `txid_current`, `pg_current_xact_id`, `pg_current_snapshot`, `pg_cancel_backend`, `pg_terminate_backend`, `pg_reload_conf`, `inet_client_addr`, `inet_server_port` |
| Size and catalog | `pg_database_size`, `pg_table_size`, `pg_relation_size`, `pg_total_relation_size`, `pg_indexes_size`, `pg_size_pretty`, `pg_size_bytes`, `pg_column_size`, `pg_get_viewdef`, `pg_get_indexdef`, `pg_get_constraintdef`, `pg_get_functiondef`, `pg_get_function_arguments`, `pg_get_function_result`, `pg_get_triggerdef`, `pg_get_partkeydef`, `pg_get_expr`, `pg_get_serial_sequence`, `pg_get_userbyid`, `format_type`, `obj_description`, `col_description`, `to_regclass`, `to_regtype`, `pg_table_is_visible` |
| Privilege inquiry | `has_table_privilege`, `has_column_privilege`, `has_any_column_privilege`, `has_schema_privilege`, `has_database_privilege`, `has_function_privilege`, `has_sequence_privilege`, `has_type_privilege`, `has_language_privilege`, `pg_has_role` |
| Large objects | `lo_create`, `lo_from_bytea`, `lo_get`, `lo_put`, `lo_open`, `loread`, `lowrite`, `lo_lseek`, `lo_tell`, `lo_close`, `lo_unlink` |

User-defined functions are called with positional arguments. Named notation
for a user-defined function (`add2(b => 5, a => 1)`) is refused with `0A000`
(`NamedArgExpr is not supported yet`); it works for built-in functions
(`make_interval(days => 3)`).

## JSON

```postgresql
SELECT '{"b":1,"a":2,"a":3}'::jsonb;                        -- {"a": 3, "b": 1}
SELECT '{"a":{"b":"x"}}'::jsonb -> 'a' ->> 'b', '{"a":{"b":"x"}}'::jsonb #>> '{a,b}';
SELECT ('{"a":[10,20]}'::jsonb)['a'][1];                    -- 20
SELECT '{"a":1,"b":2}'::jsonb @> '{"a":1}', '{"a":1}'::jsonb ? 'a';
SELECT '{"a":1}'::jsonb || '{"b":2}', '{"a":1,"b":2}'::jsonb - 'a', '{"a":{"b":1}}'::jsonb #- '{a,b}';
SELECT jsonb_set('{"a":{"b":1}}', '{a,b}', '2'), jsonb_build_object('a', 1, 'b', 'x');
SELECT * FROM jsonb_each('{"a":1,"b":"x"}');
SELECT * FROM jsonb_to_recordset('[{"a":1,"b":"x"},{"a":2}]') AS r(a int, b text);
SELECT jsonb_agg(x), jsonb_object_agg(x::text, x * 2) FROM generate_series(1,3) x;

-- SQL/JSON path
SELECT '{"a":[1,2,3]}'::jsonb @? '$.a[*] ? (@ > 2)';                           -- true
SELECT jsonb_path_query_array('{"a":[1,2,3]}', '$.a[*] ? (@ >= 2)');            -- [2, 3]
SELECT jsonb_path_exists('{"a":5}', '$.a ? (@ > $x)', '{"x":2}');               -- true
```

| | Verified |
| --- | --- |
| Operators | `->`, `->>`, `#>`, `#>>`, subscripts, `@>`, `<@`, `?`, `?\|`, `?&`, `\|\|`, `-`, `#-`, `@?`, `@@`, comparison |
| Build | `to_json`, `to_jsonb`, `row_to_json`, `array_to_json`, `json_build_object`, `jsonb_build_object`, `jsonb_build_array`, `json_object`, `jsonb_object` |
| Inspect and change | `jsonb_typeof`, `json_typeof`, `jsonb_array_length`, `jsonb_set`, `jsonb_set_lax`, `jsonb_insert`, `jsonb_strip_nulls`, `jsonb_pretty`, `jsonb_extract_path`, `json_extract_path_text` |
| Expand | `jsonb_each`, `jsonb_each_text`, `jsonb_array_elements`, `jsonb_array_elements_text`, `jsonb_object_keys`, `jsonb_to_record`, `jsonb_to_recordset`, `json_to_recordset`, `json_populate_record` |
| Path | `jsonb_path_query`, `jsonb_path_query_array`, `jsonb_path_query_first`, `jsonb_path_exists`, `jsonb_path_match`; filters, `like_regex`, `.size()`, `.double()`, `.datetime()`, `.keyvalue()` |
| Aggregate | `json_agg`, `jsonb_agg`, `json_object_agg`, `jsonb_object_agg`, with `ORDER BY`, `DISTINCT` and `FILTER` |
| Text search | `json_to_tsvector`, `jsonb_to_tsvector` |

Refused with `0A000`: `jsonb_populate_record` and `jsonb_populate_recordset`.
The SQL/JSON constructors and `JSON_TABLE` of later PostgreSQL versions are
not in PostgreSQL 15 and are not here.

## Full-text search

```sql
SELECT to_tsvector('english', 'The quick brown foxes jumped over the lazy dogs');
        -- 'brown':3 'dog':9 'fox':4 'jump':5 'lazi':8 'quick':2
SELECT websearch_to_tsquery('english', '"quick brown" -cat or dog');
        -- 'quick' <-> 'brown' & !'cat' | 'dog'
SELECT to_tsvector('english', 'quick brown fox') @@ to_tsquery('english', 'quick & fox');   -- true

CREATE TABLE docs (
    id    serial PRIMARY KEY,
    title text,
    body  text,
    tsv   tsvector GENERATED ALWAYS AS (
              setweight(to_tsvector('english', coalesce(title, '')), 'A') ||
              setweight(to_tsvector('english', coalesce(body, '')), 'B')) STORED);
CREATE INDEX docs_tsv ON docs USING gin (tsv);

SELECT id, title, ts_rank(tsv, q) AS rank
FROM docs, to_tsquery('english', 'database') q
WHERE tsv @@ q
ORDER BY rank DESC;
```

Verified: `to_tsvector`, `to_tsquery`, `plainto_tsquery`,
`phraseto_tsquery`, `websearch_to_tsquery`, `@@`, prefix matching (`run:*`),
phrase operators (`<->`), `setweight`, `ts_rank` (also with a weights array
and a normalization flag), `ts_rank_cd`, `ts_headline` with options, `strip`, `length`,
`numnode`, `querytree`, `ts_delete`, `ts_filter`, `ts_rewrite`,
`tsquery_phrase`, `tsvector_to_array`, `array_to_tsvector`, `ts_debug`,
`ts_parse`, `ts_token_type`, `ts_lexize`, `ts_stat`, `unnest(tsvector)`,
`get_current_ts_config`, and `default_text_search_config`. The `simple`,
`english`, `german` and `french` configurations were exercised;
`pg_ts_config` lists the rest. `CREATE TEXT SEARCH CONFIGURATION (COPY =
...)`, `ALTER TEXT SEARCH CONFIGURATION ... ALTER MAPPING` and `CREATE TEXT
SEARCH DICTIONARY` work.

The trigger function `tsvector_update_trigger` does not exist (`42883`); use
a generated column as above.

## Indexes

```sql
CREATE INDEX t_a ON t (a);
CREATE UNIQUE INDEX t_b_uq ON t (b);
CREATE INDEX t_ab ON t (a DESC NULLS LAST, b) INCLUDE (created);
CREATE INDEX t_lower ON t (lower(b));
CREATE INDEX t_partial ON t (a) WHERE a > 5;
CREATE INDEX CONCURRENTLY t_conc ON t (created);
CREATE INDEX t_hash ON t USING hash (b);
CREATE INDEX t_gin_c ON t USING gin (c jsonb_path_ops);
CREATE INDEX t_gist_r ON t USING gist (r);
CREATE INDEX t_spgist_p ON t USING spgist (p);
CREATE INDEX t_brin ON t USING brin (created) WITH (pages_per_range = 16);
```

`pg_am` lists `btree`, `hash`, `gin`, `gist`, `spgist` and `brin`, and
`CREATE INDEX` accepts all six, with `IF NOT EXISTS`, `CONCURRENTLY`,
`INCLUDE`, expression and partial indexes, `COLLATE`, operator classes
(`text_pattern_ops`, `jsonb_path_ops`), `NULLS NOT DISTINCT` and storage
parameters. `ALTER INDEX ... RENAME / SET`, `REINDEX` (`INDEX`, `TABLE`,
`SCHEMA`, `DATABASE`, `CONCURRENTLY`) and `DROP INDEX [CONCURRENTLY]` work,
and `pg_indexes` shows PostgreSQL's `indexdef`. The `bloom` access method is
not available (`42704`).

| Access method | Operator classes in `pg_opclass` | Measured use |
| --- | --- | --- |
| `btree` | all scalar types | Enforces `PRIMARY KEY` and `UNIQUE`. `EXPLAIN` showed `Index Scan` for equality, `IN`, range comparisons, expression indexes and the outer side of a join |
| `hash` | scalar types, arrays, `jsonb`, multiranges | `Index Scan` for equality |
| `gist` | `range_ops`, `multirange_ops`, `point_ops`, `box_ops`, `circle_ops`, `poly_ops`, `inet_ops`, `tsvector_ops`, `tsquery_ops`; scalar types with `btree_gist` | Enforces `EXCLUDE` constraints |
| `gin` | `array_ops`, `jsonb_ops`, `jsonb_path_ops`, `tsvector_ops`; scalar types with `btree_gin`; `gin_trgm_ops` with `pg_trgm` | See below |
| `spgist` | `text_ops`, `quad_point_ops`, `kd_point_ops`, `box_ops`, `poly_ops`, `range_ops`, `inet_ops` | See below |
| `brin` | minmax, minmax-multi, bloom and inclusion classes | See below |

In the plans measured for this page, the predicates `@>`, `&&` and `@@` on
`jsonb`, array, range and `tsvector` columns, `LIKE`, and `ORDER BY p <->
point` ran as a `Seq Scan` (and a `Sort`) with a GIN, GiST or SP-GiST index
present. The results are the same; only the access path differs. Check a
query with `EXPLAIN` before relying on one of these indexes for speed.

## EXPLAIN

```sql
EXPLAIN SELECT * FROM t WHERE id = 42;
--  Index Scan using t_pkey on t  (cost=0.28..8.29 rows=1 width=12)
--    Index Cond: (id = 42)

EXPLAIN (COSTS OFF) SELECT a, count(*) FROM t GROUP BY a ORDER BY a;
--  Sort
--    Sort Key: a
--    ->  HashAggregate
--          Group Key: a
--          ->  Seq Scan on t

EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM t WHERE id = 42;
```

| | |
| --- | --- |
| Statements | `SELECT`, `INSERT`, `UPDATE`, `DELETE`; `EXPLAIN ANALYZE` was run on `SELECT` and `UPDATE` |
| Options | `ANALYZE`, `VERBOSE`, `COSTS`, `BUFFERS`, `TIMING`, `SUMMARY`, `SETTINGS`, `WAL`, `FORMAT TEXT / JSON / YAML / XML` |
| Node types seen | `Seq Scan`, `Index Scan`, `Hash Join`, `Hash Left Join`, `Nested Loop`, `Sort`, `Limit`, `HashAggregate`, `Aggregate`, `Unique`, `WindowAgg`, `Append`, `Result`, `Insert`, `Update`, `Delete` |

Costs, row estimates and widths come from the server's own cost model, which
follows PostgreSQL's, and from the statistics `ANALYZE` gathers. In
0.1.0-beta.21 `EXPLAIN ANALYZE` prints `0.000` for its times; the `rows=`
figure under `actual` is the real row count.

Refused with `0A000`: `EXPLAIN` of `CREATE TABLE AS`, of `EXECUTE`, and of a
query containing `WITH RECURSIVE`.

## Transactions and isolation

```sql
BEGIN;
INSERT INTO acct VALUES (3, 1);
SAVEPOINT s1;
INSERT INTO acct VALUES (4, 1);
ROLLBACK TO SAVEPOINT s1;
RELEASE SAVEPOINT s1;
COMMIT;

BEGIN ISOLATION LEVEL SERIALIZABLE;
COMMIT;
START TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
ROLLBACK;
SET default_transaction_isolation = 'repeatable read';
RESET default_transaction_isolation;
```

`BEGIN` / `START TRANSACTION`, `COMMIT` / `END`, `ROLLBACK` / `ABORT`, `AND
CHAIN`, `SAVEPOINT`, `RELEASE`, `ROLLBACK TO`, `SET TRANSACTION`, `READ ONLY`
and `DEFERRABLE` work. After an error a transaction is aborted and every
statement answers `25P02` until `ROLLBACK`; `COMMIT` then reports `ROLLBACK`.
A write in a read-only transaction is `25006`. The default level is `read
committed`.

| Level | Measured behaviour |
| --- | --- |
| `READ COMMITTED` (the default) | Another session's uncommitted update is not seen; it is seen once committed. `READ UNCOMMITTED` is accepted |
| `REPEATABLE READ` | The snapshot does not move. Updating a row another transaction changed since the snapshot fails with `40001` `could not serialize access due to concurrent update` |
| `SERIALIZABLE` | Serializable snapshot isolation. Two transactions that each read both rows and each update a different one (write skew): the first commits, the second fails with `40001` `could not serialize access due to read/write dependencies among transactions`. The same pair commits under `REPEATABLE READ` |

An application that uses `REPEATABLE READ` or `SERIALIZABLE` must retry on
`40001`, as on PostgreSQL.

### Locks

| | |
| --- | --- |
| Row locks | A second `UPDATE` of a locked row waits and proceeds when the holder commits. `FOR UPDATE NOWAIT` answers `55P03` `could not obtain lock on row in relation "acct"`; `SKIP LOCKED` skips the row |
| `lock_timeout` | `55P03` `canceling statement due to lock timeout` |
| `statement_timeout` | `57014` `canceling statement due to statement timeout` |
| Cancel request | `57014` `canceling statement due to user request` |
| Deadlock | Detected: one session gets `40P01` `deadlock detected` |
| `LOCK TABLE` | Inside a transaction; outside one it is `25P01` |
| `pg_locks`, `pg_stat_activity` | Show the waiting lock (`granted = false`) and `wait_event_type = 'Lock'` |

### Advisory locks

`pg_advisory_lock`, `pg_try_advisory_lock`, `pg_advisory_unlock`, the
`_shared` and `_xact` variants, the two-key forms and
`pg_advisory_unlock_all` work across sessions and appear in `pg_locks` with
`locktype = 'advisory'`.

### Two-phase commit

```sql
BEGIN;
INSERT INTO acct VALUES (20, 1);
PREPARE TRANSACTION 'tx1';
SELECT gid, owner, database FROM pg_prepared_xacts;   -- tx1, postgres, postgres
COMMIT PREPARED 'tx1';                                -- or ROLLBACK PREPARED 'tx1', from any session
```

A prepared transaction survives a server restart: it is still listed in
`pg_prepared_xacts` afterwards and `COMMIT PREPARED` then makes its rows
visible. `max_prepared_transactions` is 100.

## Functions, procedures and triggers

Functions are written in `LANGUAGE sql`, `LANGUAGE plpgsql` or `LANGUAGE
internal`. `LANGUAGE c` and any other language are refused with `0A000`.

```postgresql
CREATE FUNCTION add2(a int, b int DEFAULT 10) RETURNS int
    LANGUAGE sql IMMUTABLE STRICT AS $$ SELECT a + b $$;
CREATE FUNCTION add3(a int, b int) RETURNS int LANGUAGE sql RETURN a + b;
CREATE FUNCTION rich(min numeric) RETURNS SETOF acct
    LANGUAGE sql STABLE AS $$ SELECT * FROM acct WHERE bal >= min ORDER BY id $$;
CREATE FUNCTION pairs() RETURNS TABLE (n int, sq int)
    LANGUAGE sql AS $$ SELECT g, g * g FROM generate_series(1, 3) g $$;
CREATE FUNCTION vsum(VARIADIC nums int[]) RETURNS bigint
    LANGUAGE sql AS $$ SELECT sum(n) FROM unnest(nums) n $$;
SELECT add2(1), add2(1, 2), vsum(1, 2, 3);     -- 11, 3, 6
SELECT * FROM pairs();
```

`CREATE OR REPLACE`, `OUT` / `INOUT` parameters, defaults, `VARIADIC`,
`RETURNS SETOF`, `RETURNS TABLE`, SQL-standard bodies (`RETURN expr`, `BEGIN
ATOMIC ... END`), `IMMUTABLE` / `STABLE` / `VOLATILE`, `STRICT`, `SECURITY
DEFINER`, `SET search_path`, `COST`, `ALTER FUNCTION ... RENAME /
OWNER TO / SET`, `DROP FUNCTION [IF EXISTS]` and `DROP ROUTINE` work. An
immutable function can be used in an expression index.

### PL/pgSQL

```postgresql
CREATE FUNCTION fact(n int) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE
    r bigint := 1;
BEGIN
    IF n < 0 THEN
        RAISE EXCEPTION 'negative: %', n USING ERRCODE = '22003', HINT = 'use a positive number';
    END IF;
    FOR i IN 1..n LOOP
        r := r * i;
    END LOOP;
    RETURN r;
END $$;
SELECT fact(5);     -- 120
SELECT fact(-1);    -- 22003 negative: -1, HINT: use a positive number
```

| | Verified |
| --- | --- |
| Declarations | Variables with defaults, `CONSTANT`, `%TYPE`, `%ROWTYPE`, `record`, arrays, composite variables with field assignment |
| Control flow | `IF / ELSIF / ELSE`, searched `CASE WHEN ... THEN`, `LOOP`, `WHILE`, `FOR i IN [REVERSE] a..b [BY n]`, `FOR rec IN query`, `FOR rec IN EXECUTE ... USING`, `FOREACH x IN ARRAY`, `EXIT [label] WHEN`, `CONTINUE WHEN`, block labels |
| Queries | `SELECT ... INTO [STRICT]`, `PERFORM`, `FOUND`, `GET DIAGNOSTICS n = ROW_COUNT`, `EXECUTE format(...) INTO ... USING` |
| Returning rows | `RETURN`, `RETURN NEXT`, `RETURN QUERY`, `RETURN QUERY EXECUTE` without `USING`, `RETURNS TABLE` with output-column assignment |
| Errors | `RAISE DEBUG / LOG / INFO / NOTICE / WARNING / EXCEPTION` with `USING ERRCODE, HINT, MESSAGE`, `RAISE SQLSTATE`, re-`RAISE`, `ASSERT`, `BEGIN ... EXCEPTION WHEN condition [OR condition] / WHEN SQLSTATE '...' / WHEN OTHERS`, `SQLSTATE`, `SQLERRM` |
| Cursors | Bound cursors with parameters, `refcursor`, `OPEN ... FOR [EXECUTE]`, `FETCH [direction] ... INTO`, `MOVE`, `CLOSE`, `FOR rec IN cursor`, returning a `refcursor` to the client, `UPDATE ... WHERE CURRENT OF` |
| Blocks | `DO $$ ... $$`, nested blocks, recursion |

An exception block rolls back what the block did, as a savepoint does. A
`SELECT ... INTO STRICT` that finds more than one row raises `P0003`.

Refused or failing forms, measured:

| Form | Result |
| --- | --- |
| Simple `CASE x WHEN 1 THEN ...` statement | `42703` at run time. Write the searched form, `CASE WHEN x = 1 THEN ...` |
| `RETURN QUERY EXECUTE '... $1' USING v` | `42P02` `there is no parameter $1`. Build the value into the string with `format('%L', v)` |
| `OLD` in a row trigger fired by `INSERT` | `42703` `column "old" does not exist`. Branch on `TG_OP` first |

### Procedures

```postgresql
CREATE PROCEDURE transfer(src int, dst int, amt numeric) LANGUAGE plpgsql AS $$
BEGIN
    UPDATE acct SET bal = bal - amt WHERE id = src;
    UPDATE acct SET bal = bal + amt WHERE id = dst;
    COMMIT;
END $$;
CALL transfer(1, 2, 10);
```

`CALL`, `INOUT` parameters (the value comes back as a result row), `COMMIT`
and `ROLLBACK` inside a procedure, SQL-language procedures and `CALL` from a
`DO` block work. A procedure that commits, called inside an explicit
transaction, fails with `2D000` `invalid transaction termination`, as on
PostgreSQL.

### Triggers

```postgresql
CREATE FUNCTION norm_fn() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.owner := lower(NEW.owner);
    IF NEW.bal < 0 THEN RAISE EXCEPTION 'negative balance'; END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER acct_norm BEFORE INSERT OR UPDATE OF owner, bal ON acct
    FOR EACH ROW WHEN (NEW.owner IS NOT NULL) EXECUTE FUNCTION norm_fn();
```

| | Verified |
| --- | --- |
| Timing and events | `BEFORE`, `AFTER`, `INSTEAD OF` (on views); `INSERT`, `UPDATE [OF columns]`, `DELETE`, `TRUNCATE` |
| Level | `FOR EACH ROW`, `FOR EACH STATEMENT`, `WHEN (condition)` |
| Transition tables | `REFERENCING NEW TABLE AS name` in statement triggers |
| Row triggers | Changing `NEW`, returning `NULL` to skip the row, raising to abort |
| Variables | `TG_NAME`, `TG_WHEN`, `TG_LEVEL`, `TG_OP`, `TG_TABLE_NAME`, `TG_TABLE_SCHEMA`, `TG_NARGS`, `TG_ARGV` |
| Constraint triggers | `CREATE CONSTRAINT TRIGGER ... DEFERRABLE INITIALLY DEFERRED` fires at `COMMIT` |
| Management | `CREATE OR REPLACE TRIGGER`, `ALTER TRIGGER ... RENAME`, `ALTER TABLE ... ENABLE / DISABLE TRIGGER name / ALL / USER`, `DROP TRIGGER`; `pg_trigger`, `pg_get_triggerdef`, `information_schema.triggers` |

`INSERT ... RETURNING` through an `INSTEAD OF` trigger is refused with
`0A000`. The built-in trigger functions
`suppress_redundant_updates_trigger` and `tsvector_update_trigger` do not
exist (`42883`).

### Event triggers and rules

Event triggers on `ddl_command_end` and `sql_drop` fire, with `TG_EVENT`,
`TG_TAG`, a `WHEN TAG IN (...)` filter, `pg_event_trigger_ddl_commands()`
and `pg_event_trigger_dropped_objects()`. `ALTER EVENT TRIGGER ... DISABLE`
and `DROP EVENT TRIGGER` work.

```sql
CREATE RULE rt_ins AS ON INSERT TO rt DO ALSO INSERT INTO rlog VALUES (NEW.a, 'ins');
CREATE RULE rt_del AS ON DELETE TO rt DO INSTEAD UPDATE rt SET b = 'deleted' WHERE a = OLD.a;
CREATE RULE rv_ins AS ON INSERT TO rv DO INSTEAD INSERT INTO rt VALUES (NEW.a, NEW.b);
```

`DO ALSO` and `DO INSTEAD` rules with `INSERT`, `UPDATE` or `NOTHING`
actions, conditional rules, `ALTER RULE ... RENAME`, `DROP RULE` and
`pg_rules` work. A statement on a table whose rule action is `NOTIFY` is
refused with `0A000`.

## Security

Logins, passwords, TLS and `pg_hba.conf` are in
[The PostgreSQL server](postgres-server.md). This section is the SQL side.

```sql
CREATE ROLE app_ro;
CREATE ROLE bob LOGIN PASSWORD 'secret';
GRANT app_ro TO bob;
GRANT SELECT ON notes TO app_ro;
GRANT SELECT (id, body), UPDATE (body) ON notes TO bob;
GRANT INSERT, DELETE ON notes TO bob WITH GRANT OPTION;
GRANT USAGE ON SCHEMA priv TO bob;
GRANT USAGE, SELECT ON SEQUENCE nseq TO bob;
GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA priv TO app_ro;
REVOKE EXECUTE ON FUNCTION f1() FROM PUBLIC;
ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO app_ro;
```

`CREATE / ALTER / DROP ROLE` (and `USER`, `GROUP`) with `LOGIN`,
`SUPERUSER`, `CREATEDB`, `CREATEROLE`, `BYPASSRLS`, `CONNECTION LIMIT`,
`VALID UNTIL` and `PASSWORD` work; passwords are stored as SCRAM-SHA-256
verifiers. `SET ROLE` to a role one is a member of, `RESET ROLE`, `ALTER ROLE
... SET name = value`, `REASSIGN OWNED` and `DROP OWNED` work. A role that
still owns objects or holds privileges cannot be dropped (`2BP01`). `ALTER
ROLE ... RENAME TO` fails with `42601`. The predefined roles
(`pg_read_all_data`, `pg_monitor` and the rest) exist and can be granted, but
in the probe a member of `pg_read_all_data` was still refused `SELECT` on a
table it had no grant on; grant the privileges themselves.

What is enforced for a role that is not a superuser, as measured:

| Check | Refusal |
| --- | --- |
| Table `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE` | `42501` `permission denied for table notes` |
| Column privileges | A granted column list is readable and updatable; any other column is `42501` |
| Schema `USAGE` | `42501` `permission denied for schema priv` |
| Sequence `USAGE` | `42501` `permission denied for sequence nseq` |
| Function `EXECUTE`, after it is revoked from `PUBLIC` | `42501` `permission denied for function f1` |
| Role membership | Privileges of a role are inherited by its members; `SET ROLE` to a role one is not a member of is `42501` |
| `WITH GRANT OPTION` | Recorded (`bob=a*d*/postgres` in `relacl`); the grantee can grant the privilege on |
| `SECURITY DEFINER` | The function runs as its owner |
| Superuser-only data | `pg_authid`, `pg_shadow`, `ALTER SYSTEM`, `pg_reload_conf()`, `pg_read_file()` are `42501` |
| `NOLOGIN` | `FATAL: role "r" is not permitted to log in` |

`has_table_privilege` and the other inquiry functions,
`information_schema.table_privileges`, `relacl` and `attacl` report the
grants.

```{warning}
In 0.1.0-beta.21 ownership and role-attribute checks on DDL are not
enforced. In the probes behind this page a login role with no privileges and
no memberships created tables in `public`, altered and dropped tables,
views and schemas owned by `postgres`, dropped a database, and ran
`CREATE ROLE ... SUPERUSER` and `ALTER ROLE ... SUPERUSER` on itself.
(`CREATE DATABASE` was refused, `42501`.)
Roles confine reading and writing data; do not rely on them to confine DDL
or role management. Give a login to a client only if it may be trusted with
the whole server.
```

### Row-level security

```sql
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_rows ON notes USING (owner = current_user) WITH CHECK (owner = current_user);
CREATE POLICY ro_all ON notes FOR SELECT TO app_ro USING (true);
CREATE POLICY locked ON notes AS RESTRICTIVE FOR UPDATE TO bob USING (hidden <> 'locked');
```

With these policies `bob` sees and changes only his own rows, an insert or
update that would produce another owner's row fails with `42501` `new row
violates row-level security policy for table "notes"`, a member of `app_ro`
reads every row, and the restrictive policy removes rows from `bob`'s
updates. The table owner and superusers bypass the policies unless `FORCE
ROW LEVEL SECURITY` is set on the table. `ALTER POLICY` (`RENAME`, `USING`), `DROP
POLICY`, `BYPASSRLS` and the `pg_policies` view work.
`row_security_active()` is refused with `0A000`.

## COPY

```sql
COPY cp FROM STDIN;
COPY cp (id, name) FROM STDIN WITH (FORMAT csv, HEADER true, DELIMITER ';', NULL 'NULL', QUOTE '"');
COPY cp (id) FROM STDIN WHERE id > 100;
COPY cp TO STDOUT;
COPY cp (id, name) TO STDOUT WITH (FORMAT csv, HEADER, FORCE_QUOTE (name));
COPY (SELECT id, name FROM cp WHERE id < 3 ORDER BY id) TO STDOUT (FORMAT csv, DELIMITER '|', NULL '?');
COPY cp (id, name) TO STDOUT (FORMAT binary);
COPY cp2 FROM STDIN (FORMAT binary);
```

| | |
| --- | --- |
| Direction | `FROM STDIN`, `TO STDOUT`, a table with an optional column list, or `(SELECT ...)` / `(VALUES ...)` for output |
| Formats | `text`, `csv`, `binary`; a binary dump loads back |
| Options | `HEADER`, `DELIMITER`, `NULL`, `QUOTE`, `FORCE_QUOTE`, `FORCE_NULL`, `ENCODING`, `WHERE` |
| Errors | Bad input is the type's own error, for example `22P02 invalid input syntax for type integer: "notanint"` |
| Clients | psycopg's `copy()` including `write_row()` in binary, and `psql`'s `\copy` |

Refused with `0A000`: `COPY` to or from a server-side file or `PROGRAM`
(`COPY to or from a server-side file is not supported yet`), `HEADER MATCH`,
and `COPY (INSERT ... RETURNING ...) TO`. Use `\copy` or the driver's copy
API to move a file through the client.

## Cursors

```sql
BEGIN;
DECLARE c CURSOR FOR SELECT g FROM generate_series(1, 10) g;
FETCH 3 FROM c;
MOVE 2 IN c;
FETCH ALL FROM c;
CLOSE c;

DECLARE sc SCROLL CURSOR FOR SELECT g FROM generate_series(1, 5) g;
FETCH LAST FROM sc;
FETCH ABSOLUTE 2 FROM sc;
FETCH BACKWARD 2 FROM sc;
COMMIT;
```

`DECLARE` with `SCROLL`, `NO SCROLL`, `BINARY`, `INSENSITIVE`, `ASENSITIVE`
and `WITH HOLD`; `FETCH` / `MOVE` with `NEXT`, `PRIOR`, `FIRST`, `LAST`,
`ABSOLUTE n`, `RELATIVE n`, `FORWARD` / `BACKWARD` `n` / `ALL`; `CLOSE` and
`CLOSE ALL`; `pg_cursors`. A `WITH HOLD` cursor is readable after `COMMIT`.
Fetching backward from a `NO SCROLL` cursor is `55000`. psycopg's named
(server-side) cursors work.

## LISTEN and NOTIFY

```sql
LISTEN ch1;
NOTIFY ch1, 'hello';
SELECT pg_notify('ch1', 'from a function');
SELECT * FROM pg_listening_channels();
UNLISTEN ch1;       -- or UNLISTEN *
```

A notification reaches every listening session, including an idle one and
the sender itself. One sent inside a transaction is delivered at `COMMIT`
and dropped on `ROLLBACK`. A payload of 8,000 bytes is refused with `22023`
`payload string too long`.

## Prepared statements and the wire protocol

```postgresql
PREPARE p1 (int, text) AS SELECT $1 + 1, upper($2);
EXECUTE p1 (41, 'x');       -- 42, X
SELECT name, parameter_types FROM pg_prepared_statements;
DEALLOCATE p1;              -- or DEALLOCATE ALL
```

| Protocol feature | Measured with |
| --- | --- |
| Simple query, several statements in one message | psycopg, `psql` |
| Extended query: Parse / Bind / Describe / Execute, `$n` parameters | psycopg server-side prepared statements |
| Text and binary parameter and result formats | `int`, `text`, `date`, `numeric`, `uuid`, `jsonb`, `int[]`, `bytea`, `timestamptz`, `bool`, `float8` round-trip in both |
| Pipeline mode | psycopg `conn.pipeline()` |
| Row descriptions with type OIDs and type modifiers | `numeric(10,2)` reports precision 10, scale 2 |
| `COPY` sub-protocol | Text, CSV, binary |
| Asynchronous `NotificationResponse` and `NoticeResponse` | `LISTEN` / `NOTIFY`, `RAISE NOTICE` |
| Cancel request | `57014` |
| Startup `options` (`-c name=value`) and `application_name` | Applied to the session |
| Parameter status | `server_version` 15.19, `server_encoding` UTF8, `client_encoding`, `DateStyle`, `TimeZone`, `integer_datetimes`, `standard_conforming_strings` |

Protocol version 3. `SET client_encoding` is accepted. A parameterised
statement holding more than one command is `42601`, as on PostgreSQL. A
replication connection (`replication=database`) is not served:
`IDENTIFY_SYSTEM` is a syntax error.

## Catalogs and introspection

`pg_catalog` holds 64 tables and 75 views, and `information_schema` 69
relations, with PostgreSQL's names and columns, so the queries that clients
and tools send for reflection run unchanged.

| Tool | Verified |
| --- | --- |
| `psql` 15 | `\d`, `\d table`, `\d+`, `\dt`, `\di`, `\dv`, `\ds`, `\df`, `\dn`, `\du`, `\l`, `\dx`, `\dT`, `\dp`, `\sf`, `\sv`, `\dd`, `\dy`, `\dRp`, `\des`, `\dP`, `\db`, `\dA`, `\dF`, `\do`, `\dc`, `\dD`, `\ddp`, `\dconfig`, `\copy`, `\x`, `\conninfo` |
| `pg_dump` 15 | `--schema-only`, `--data-only --inserts`, and a full dump restored into a new database with `psql` |

| Question | Query |
| --- | --- |
| Tables | `SELECT table_schema, table_name, table_type FROM information_schema.tables`, or `pg_tables` |
| Columns | `information_schema.columns`, or `pg_attribute` with `format_type(atttypid, atttypmod)` |
| Constraints | `pg_constraint` with `pg_get_constraintdef(oid)`; `information_schema.table_constraints`, `key_column_usage` |
| Indexes | `pg_indexes`, `pg_index` with `pg_get_indexdef(indexrelid)` |
| Views | `pg_get_viewdef('v'::regclass)`, `information_schema.views` |
| Functions | `pg_proc`, `pg_get_functiondef(oid)`, `information_schema.routines` |
| Sequences | `pg_sequences`, `information_schema.sequences` |
| Roles and grants | `pg_roles`, `pg_auth_members`, `information_schema.table_privileges` |
| Sessions and locks | `pg_stat_activity`, `pg_locks`, `pg_prepared_xacts`, `pg_cursors`, `pg_prepared_statements` |
| Settings | `SHOW name`, `pg_settings` (354 rows), `current_setting()`, `set_config()` |
| Statistics | `pg_stats`, `pg_stat_user_tables`, `pg_stat_user_indexes`, `pg_stat_database` |
| Extensions | `pg_extension`, `pg_available_extensions` |

`SET`, `SET LOCAL`, `RESET`, `RESET ALL`, custom settings (`SET
myapp.tenant = '42'`), `SET search_path`, `SET TIME ZONE` and per-role
settings (`ALTER ROLE ... SET`, applied at the role's next login) work. An unknown setting is `42704` and a
bad value `22023`. `SHOW ALL` fails with `42704`; query `pg_settings`.

## Extensions

`CREATE EXTENSION` installs one of the eight extensions the server carries.
Until it has run, the extension's types and functions do not exist, as on
PostgreSQL. Any other name answers `0A000` `extension "ltree" is not
available`.

| Extension | Verified | Not available |
| --- | --- | --- |
| `plpgsql` | Installed in every database. See [PL/pgSQL](#plpgsql) | |
| `hstore` | The type and its literals; `->`, `?`, `?&`, `?\|`, `\|\|`, `-`, `@>`, `<@`; `akeys`, `avals`, `hstore(k, v)`, `hstore(keys[], values[])`, `exist`, `defined`, `delete`, `hstore_to_json`, `hstore_to_jsonb`; btree and hash indexes | `each`, `slice`, `hstore_to_array`, `hstore_to_matrix`, `populate_record`, `hstore(record)`, `hstore(text[])`, casts to `json` / `jsonb`, GIN and GiST indexes |
| `citext` | Case-insensitive `=`, `<`, `LIKE`, `IN`, `~`; primary key and unique enforcement; `count(DISTINCT)`; `replace`, `regexp_replace`, `regexp_match`, `split_part`, `strpos`, `translate` | |
| `pgcrypto` | `digest` (`md5`, `sha1`, `sha224`, `sha256`, `sha384`, `sha512`), `hmac`, `crypt` with `gen_salt('bf' / 'md5' / 'des' / 'xdes')`, `gen_random_bytes`, `encrypt` / `decrypt` (`aes`, `bf`, `3des`; `cbc` and `ecb`), `encrypt_iv` / `decrypt_iv`, `pgp_sym_encrypt` / `pgp_sym_decrypt` and the `_bytea` forms, `armor`, `dearmor`, `pgp_key_id` | `pgp_armor_headers` |
| `pg_trgm` | `similarity`, `word_similarity`, `strict_word_similarity`, `show_trgm`, `show_limit`, `set_limit`, operators `%`, `<%`, `%>`, `<<%`, `<->`, `<<->`; `gin_trgm_ops` and `gist_trgm_ops` indexes | |
| `btree_gin` | GIN indexes over scalar columns | |
| `btree_gist` | GiST indexes and `EXCLUDE` constraints over scalar columns (`room WITH =`) | The distance operator `<->` on `int` and `date` |
| `postgis` | The `geometry` type with WKT, EWKT and hex EWKB input, `geometry(Point, 4326)` column declarations, `ST_AsText`, `ST_AsEWKT`, `ST_GeomFromText`, `ST_GeomFromEWKT`, `ST_GeomFromGeoJSON`, `ST_SRID` | Every other `ST_` function probed (`ST_MakePoint`, `ST_SetSRID`, `ST_Distance`, `ST_DWithin`, `ST_Contains`, `ST_Intersects`, `ST_Area`, `ST_Buffer`, `ST_Transform`, `ST_AsGeoJSON` and more: `42883`), the `geography` type, spatial operators, GiST indexes on `geometry`, `spatial_ref_sys`, `geometry_columns`. A column's type modifier does not constrain the geometry kind or SRID stored |

```sql
CREATE EXTENSION hstore;
SELECT 'a=>1, b=>2'::hstore -> 'a', 'a=>1'::hstore || 'c=>3';

CREATE EXTENSION citext;
CREATE TABLE account (email citext PRIMARY KEY);
INSERT INTO account VALUES ('A@b.c');
INSERT INTO account VALUES ('a@B.C');     -- 23505 duplicate key

CREATE EXTENSION pgcrypto;
SELECT encode(digest('a', 'sha256'), 'hex');
SELECT crypt('pw', gen_salt('bf', 6));

CREATE EXTENSION pg_trgm;
SELECT w, similarity(w, 'postgre') FROM tg WHERE w % 'postgre' ORDER BY 2 DESC;
```

`gen_random_uuid()` and `md5()` are built in and need no extension.

## Foreign data, publications and subscriptions

These statements create catalog objects and do nothing else.

| Statement | What it does |
| --- | --- |
| `CREATE FOREIGN DATA WRAPPER`, `CREATE SERVER`, `CREATE USER MAPPING`, `CREATE FOREIGN TABLE` | The objects are recorded. No wrapper has a handler, so reading a foreign table or `IMPORT FOREIGN SCHEMA` fails with `55000` `foreign-data wrapper "fdw1" has no handler`. `postgres_fdw` and `file_fdw` are not available |
| `CREATE PUBLICATION` | Recorded; `pg_publication_tables` lists the tables. Nothing is published to another server |
| `CREATE SUBSCRIPTION ... WITH (connect = false)` | Recorded. With the default `connect = true` it is refused: `0A000` `this server does not connect to a publisher` |
| Replication slots | `pg_create_logical_replication_slot` and `pg_create_physical_replication_slot` are `0A000`; `pg_replication_slots` and `pg_stat_replication` are empty |

## Storage

A SQL table is stored in WiredTiger in the on-disk format of `mongod` 8.2.
`secantusd-mdb` can open a store that `secantusd-pg` wrote and read a table
as a collection, with the `PRIMARY KEY` as `_id`. That is a hand-off: the two
servers never serve one directory at the same time, because WiredTiger's
exclusive lock makes the second one exit. The reverse does not work: a
collection written through MongoDB is not visible to SQL.

## Not supported

The server answers what it does not implement with SQLSTATE **`0A000`**
(`feature_not_supported`) and a message naming the feature, and does not
accept a statement and do something else. `0A000` therefore means "valid
PostgreSQL that this server does not run yet"; other SQLSTATEs are the ones
PostgreSQL gives. The open differences from PostgreSQL 15, one item each
with a failing test, are in
[`tasks/backlog-rust-postgres.md`](https://github.com/jdrumgoole/SecantusDB/blob/main/tasks/backlog-rust-postgres.md).

Single-node by design, and not planned: streaming replication, hot standby,
logical decoding, and a publisher or subscriber that moves data.

Refusals measured while writing this page:

| Statement or feature | SQLSTATE | Message |
| --- | --- | --- |
| `CREATE EXTENSION ltree` (also `vector`, `uuid-ossp`, `unaccent`, `tablefunc`, `fuzzystrmatch`, `intarray`, `pg_stat_statements`, `postgres_fdw`, `file_fdw`) | `0A000` | `extension "ltree" is not available` |
| `CREATE FUNCTION ... LANGUAGE c` or `plpython3u` | `0A000` | `CREATE FUNCTION in language "c" is not supported yet` |
| Named notation for a user-defined function, `f(b => 5)` | `0A000` | `NamedArgExpr is not supported yet` |
| `XMLTABLE(...)` | `0A000` | `RangeTableFunc is not supported yet` |
| `COPY ... TO / FROM 'file'`, `COPY ... PROGRAM` | `0A000` | `COPY to or from a server-side file is not supported yet` |
| `COPY ... (HEADER MATCH)` | `0A000` | `COPY ... HEADER MATCH is not supported yet` |
| `COPY (INSERT ... RETURNING ...) TO STDOUT` | `0A000` | `COPY without a table is not supported yet` |
| `ALTER TABLE ... ALTER COLUMN ... RESTART / SET GENERATED / DROP IDENTITY`, `SET COMPRESSION`, `REPLICA IDENTITY`, `SET TABLESPACE`, `SET ACCESS METHOD`, `SET WITHOUT OIDS` | `0A000` | `ALTER TABLE this action is not supported yet` |
| `ALTER TABLE ... ALTER COLUMN ... DROP EXPRESSION` | `0A000` | `ALTER TABLE ALTER COLUMN ... EXPRESSION is not supported yet` |
| `ALTER TABLE ... INHERIT / NO INHERIT` | `0A000` | `ALTER TABLE INHERIT is not supported yet` |
| `ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY` | `0A000` | `DETACH PARTITION CONCURRENTLY is not supported yet` |
| `EXCLUDE USING gist (expression WITH &&)` | `0A000` | `an EXCLUDE over an expression is not supported yet` |
| `CREATE TEMP VIEW` | `0A000` | `CREATE TEMP VIEW is not supported yet` |
| `INSERT` on a table with a `DO ALSO NOTIFY` rule | `0A000` | `this INSERT on a relation with rules` |
| `INSERT ... RETURNING` through an `INSTEAD OF` trigger | `0A000` | `RETURNING through an INSTEAD OF trigger is not supported yet` |
| `CREATE SUBSCRIPTION` with `connect = true` | `0A000` | `CREATE SUBSCRIPTION with connect = true is not supported: this server does not connect to a publisher` |
| `EXPLAIN CREATE TABLE AS ...`, `EXPLAIN EXECUTE ...` | `0A000` | `EXPLAIN of this statement is not supported yet` |
| `EXPLAIN` of a query with `WITH RECURSIVE` | `0A000` | `WITH RECURSIVE is not supported yet` |
| `SET TRANSACTION SNAPSHOT`, `pg_export_snapshot()` | `0A000` | `this SET form is not supported yet` |
| `LOAD 'library'` | `0A000` | `LoadStmt is not supported yet` |
| `pg_stat_bgwriter` | `0A000` | `pg_stat_bgwriter is not supported: this server has no background writer` |
| `timeofday()`, `current_query()`, `pg_trigger_depth()`, `pg_notification_queue_usage()`, `pg_get_ruledef()`, `pg_jit_available()`, `pg_xact_status()`, `pg_xact_commit_timestamp()`, `pg_switch_wal()`, `pg_create_restore_point()`, `pg_ls_dir()`, `pg_read_file()`, `pg_stat_file()`, `pg_rotate_logfile()`, `pg_index_column_has_property()`, `pg_indexam_has_property()`, `pg_partition_tree()`, `row_security_active()`, `lo_import()`, `lo_export()`, `jsonb_populate_record()`, `jsonb_populate_recordset()`, the replication-slot functions | `0A000` | `function timeofday() is not supported yet` |
| `LANGUAGE plpgsql`: simple `CASE x WHEN ...` statement | `42703` | `column "__Case__Variable_2__" does not exist` |
| `LANGUAGE plpgsql`: `RETURN QUERY EXECUTE ... USING` | `42P02` | `there is no parameter $1` |
| `LANGUAGE plpgsql`: `OLD` in an `INSERT` row trigger | `42703` | `column "old" does not exist` |
| `x LIKE ANY (array)`, `x ~ ANY (array)` | `42883` | `operator does not exist: text ~~ text` |
| `text ^@ text` (use `starts_with`) | `42883` | `operator does not exist: text ^@ text` |
| `RETURNING tableoid` | `42703` | `column "tableoid" does not exist` |
| `SHOW ALL` | `42704` | `unrecognized configuration parameter "all"` |
| `ALTER ROLE ... RENAME TO` | `42601` | `RENAME without a relation` |
| `suppress_redundant_updates_trigger()`, `tsvector_update_trigger()` | `42883` | `function suppress_redundant_updates_trigger() does not exist` |
| `CREATE INDEX ... USING bloom` | `42704` | `access method "bloom" does not exist` |

## Drivers and tools

The unmodified test suites of several clients run against `secantusd-pg`
every week. Their reports say what passed and what did not:

| Suite | Report |
| --- | --- |
| psycopg 3 | [validation-report-psycopg-rust-server](validation-report-psycopg-rust-server.md) |
| SQLAlchemy dialect compliance | [validation-report-sqlalchemy-rust-server](validation-report-sqlalchemy-rust-server.md) |
| pgx (Go) | [validation-report-pgx-rust-server](validation-report-pgx-rust-server.md) |
| pgJDBC | [validation-report-pgjdbc-rust-server](validation-report-pgjdbc-rust-server.md) |
| pgtest wire protocol | [validation-report-pgtest-rust-server](validation-report-pgtest-rust-server.md) |
| sqllogictest | [validation-report-slt-rust-server](validation-report-slt-rust-server.md) |
| pgbench and psql stress | [validation-report-sqlstress-rust-server](validation-report-sqlstress-rust-server.md) |

Connection strings for each client are in
[The PostgreSQL server](postgres-server.md).
