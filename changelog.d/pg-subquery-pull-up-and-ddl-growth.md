### The PostgreSQL server merges subqueries into the query over them, and its DDL costs the same beside any number of tables

Two things slowed real applications. The first value of an enum, composite or domain type on an asyncpg connection ran a query over the type catalog that took seconds: the query reads one type from a subquery that, for every type in the database, aggregates the type's columns, and the subquery was computed whole. And each `CREATE INDEX`, `ALTER TABLE` and `DROP TABLE` read the whole catalog, so that they slowed with every table a schema had, and a block that made 400 tables took 40 seconds.

A subquery in FROM, a view or a CTE read once is now merged into the query, as PostgreSQL's planner merges it: only the rows its conditions keep and the outputs it reads are computed. Conditions on a subquery that cannot be merged -- one with GROUP BY, DISTINCT, a window function or a UNION -- move inside it where PostgreSQL moves them. So `SELECT * FROM a_view WHERE id = 77` reads one row by the primary key rather than every row of the view. And a DDL statement reads what it names: the indexes, types and dependents of its own table.

#### Added

- `secantus-pgplan`: `pull_up_subqueries` for a statement that is run (`prepjointree.rs`), and `subquery_push_qual` for the subqueries that stay whole (`subquery_push_qual.rs`). Simple subqueries, views and non-recursive CTE references are merged, under outer joins with their outputs held to the nullable side, and never past a LIMIT, DISTINCT, aggregate, window function, set operation, volatile output or locking clause.

#### Changed

- `secantusd-pg`: a join of system catalogs copies only the columns it reads, and reads of a catalog only the rows its other side has a partner for.
- `secantusd-pg`: the rows of `pg_type` are built once for a catalog version and shared between sessions.
- `secantus-storage`: a transaction keeps the index lists and index names it has read of its own changes until they change again. Nothing is kept for a MongoDB transaction, which holds its creates until it commits.

#### Fixed

- `secantusd-pg`: `CREATE TABLE`, `CREATE INDEX`, `ALTER TABLE` and `DROP` cost the same however many tables there are; inside a block that has made hundreds itself, a little more. They listed every table's indexes, every type, every relation's page model or every dependency. What still grows is the first catalog query over `pg_type` after a schema change, which builds the rows of every type again.
- `secantusd-pg`: an alias list with more names than its table has columns answers 42P10, as PostgreSQL does, and a grouping error over a subquery names the column by the subquery's alias.
- `secantusd-pg`: a `LIMIT` or `OFFSET` in a LATERAL or correlated subquery may read the outer row (it answered 42P10), and an untyped parameter beside `IS DISTINCT FROM`, in `NULLIF`, or beside `min`, `max` or `count` in `COALESCE` or `CASE` is described with its partner's type, not `text`. Both stopped pgqueuer's dequeue.
- `secantusd-pg`: a CTE read both by a write in its WITH and by the query runs once where its body holds a subquery. It ran once for each, so `nextval` drew twice and the query joined to nothing: pgqueuer's enqueue wrote its jobs and returned none.
- `secantusd-pg`: `NOTIFY` reaches the listeners of its own database only. It reached every session listening on the channel, whatever database it was connected to.
- `secantusd-pg`: `RETURNING t.*` of an `UPDATE` or `DELETE` whose FROM holds a join returns the table's columns. It returned one column of the whole row.
- `secantusd-pg`: a DEFAULT such as `date_trunc('sec', now() at time zone 'UTC')` is accepted. The call inside was typed as `text`, and `CREATE TABLE` answered 42883.
