### Random queries against PostgreSQL 15 find wrong answers in the PostgreSQL server, and they are fixed

`tools/probes/pg_random_queries.py` makes random queries over a fixed set of tables -- subqueries in every place, joins of every kind, views, CTEs, windows, set operations, grouping sets and DML, with parameters -- runs each on `secantusd-pg` and on PostgreSQL 15, and compares the rows, the columns' types and modifiers and the errors, then cuts a difference down to a small query. `tools/probes/pg_random_ddl.py` does the same for DDL in transactions, with savepoints and several sessions. The worst of what they found had been there for some time: an `UPDATE ... FROM` or `DELETE ... USING` could write rows PostgreSQL leaves alone.

#### Added

- `tools/probes/pg_random_queries.py` and `tools/probes/pg_random_ddl.py`, the two probes, and `tools/probes/pg_record_answers.py`, which records PostgreSQL's answers to a file of statements for `crates/secantus-pg/tests/recorded_answers.rs` to hold the server to.

#### Fixed

- `secantusd-pg`: a bare column name in a correlated subquery is the outer query's only where no nearer query has a column of the name. In `select ... (select count(*) from (select id from t1 where f) s where f) from t2`, the `f` inside the derived table was read from `t2`. `UPDATE ... FROM (subquery)` and `DELETE ... USING (subquery)` are planned as such a subquery, so a name both tables have picked the wrong rows to write.
- `secantusd-pg`: an aggregate of an outer query, written in a subquery's own FROM, is computed over the outer query's rows rather than row by row, and is refused with 42803 where PostgreSQL refuses it.
- `secantusd-pg`: a LATERAL subquery inside a JOIN reads the items to the left of that join. It read NULL.
- `secantusd-pg`: a subquery's enum value is compared, sorted and aggregated by its position in the type rather than by its text, and `SELECT DISTINCT` over an enum, a network address or a collated column may have an ORDER BY. It was refused with 42P10.
- `secantusd-pg`: an enum or a network address is compared by its own order inside `(a < b) IS TRUE`, an aggregate's `FILTER`, an array subscript and a `GROUP BY` expression, and sorts by it in a set operation's `ORDER BY` and under `SELECT * ... ORDER BY <position>`. Each of these compared the text: `count(*) FILTER (WHERE mood < 'happy')` counted the wrong rows.
- `secantusd-pg`: a qualified name in ORDER BY is the table's column, not an output column of the same name (`select f as a, ... from t order by t.a`).
- `secantusd-pg`: a scalar subquery over a `timestamptz(n)` column answers the instant in a session outside UTC; it was off by the zone's offset.
- `secantusd-pg`: a literal compared with a subquery's output is read as the output's type: `select ... from (select b as k from t) x where k = 'a'` was refused with 22P02 when `t` had an integer `k` of its own. A subquery in FROM, inside a scalar subquery with a WHERE, may read the outer query's columns by their bare names; that was 42703.
- `secantusd-pg`: a grouped `char(n)` column, and a `min` or `max` of one, keeps its blanks through a set operation, and groups of computed `char(n)` values sort without them.
- `secantusd-pg`: a volatile CTE that both a data-modifying CTE and the query read runs once, in `WITH RECURSIVE` too, and describing a statement no longer runs a volatile CTE that one of its subqueries reads: `nextval` drew when a client prepared the statement.
- `secantusd-pg`: in a session outside UTC, a date compared with a timestamp, `timestamptz IN (subquery of local times)` and an interval divided by a number answer as PostgreSQL does.
- `secantusd-pg`: a result column keeps its type modifier (`char(3)`, `varchar(4)`, `numeric(6,2)`, `timestamp(3)`, `interval day to second(3)`, `bit(4)`) through a subquery merged into the query, GROUP BY, a subquery inside a subquery, LATERAL, an array subscript and a cast over an aggregate, and has none after `NULLIF` over `varchar`. A set operation is described with the common type of its two sides; it was described with the left side's.
- `secantusd-pg`: `ALTER TABLE ... ALTER COLUMN ... TYPE` refuses a column that a view, a rule, a trigger's definition or a policy reads, with PostgreSQL's 0A000. It changed the column under the view.
- `secantusd-pg`: a join whose WHERE is false or NULL by itself reads nothing. It joined every pair of rows first, and a cross join of two large subqueries could use up the server's memory.
- `secantusd-pg`: the first query after a schema change no longer grows with the number of tables.
- `secantusd-pg`: `ctid` may be a subquery's output and be joined on; a subquery may stand in a window's PARTITION BY and ORDER BY and in an aggregate's ORDER BY; a subquery may read a view that holds a correlated subquery; a set-returning function's alias names its column.
- `secantusd-pg`: a `DEFERRABLE INITIALLY IMMEDIATE` constraint is checked at the end of the statement and is no arbiter of `ON CONFLICT`; `DROP SEQUENCE` of one a default uses is 2BP01, and a sequence goes with the column that owns it; `pg_indexes` lists the indexes of partitions.
