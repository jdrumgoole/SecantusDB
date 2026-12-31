### PostgreSQL server: `pg_tables` shows each table's owner

`pg_tables` gave the connected user as the owner of every table. The owner
itself was stored correctly, and `pg_dump` wrote it out.

#### Fixed

- `pg_tables` is a view over `pg_class`, as in PostgreSQL: the owner, the
  tablespace, `hasindexes`, `hasrules`, `hastriggers` and `rowsecurity` are the
  table's own. It lists every system table and no materialized view
  (`test_pg_tables_and_pg_matviews_are_views_over_pg_class`).
- `pg_matviews` gives the view's owner and whether it has an index.
