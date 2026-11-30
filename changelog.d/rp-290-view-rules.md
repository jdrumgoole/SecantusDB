### Reading a view counts the catalog reads its rules cost

PostgreSQL keeps a view as a rule in `pg_rewrite`. To use a view, a session
reads its rules, fetches any too large for the row from `pg_rewrite`'s TOAST
table, and rewrites the query: it opens every relation the view names, checks
each column of the view's joins, and goes on into the views, subqueries and
CTEs inside it. The Rust PostgreSQL server's catalog statistics counted one
`pg_rewrite` row and nothing else. Preparing `select ... from
pg_stat_user_tables` scans `pg_attribute_relid_attnum_index` 66 times on
PostgreSQL 15.20, and `PREPARE` counted nothing here.

The server now follows those steps from the rule trees it already answers
`pg_rewrite` with. It works out which rules are stored out of line the way
PostgreSQL does, by compressing them. `PREPARE` of a SELECT counts its
analysis and rewriting. Prepared as `select 1 from <view>`, each of the 134
system views this server answers counts exactly what PostgreSQL 15.20 does,
TOAST reads included.

The trees are built once per process. A server's first use of a system view
now takes about 150 ms (release build, Apple M1) if nothing has built them
yet, as the first read of `pg_rewrite` already did; later reads are as fast
as before. The catalog rows they are built from are now shared with `CREATE
VIEW`, which read them separately.

#### Fixed

- `secantus-pg`: a view's rules (all three of `pg_settings`'), their TOAST
  fetches, the rewriting of system and user views, and SQL `PREPARE` of a
  SELECT count their catalog reads in `pg_stat_sys_tables` and
  `pg_stat_sys_indexes`. Fixes part of RP-290
  (tests/backlog/test_rp_catalog_reads.py::test_a_views_rules_are_read_and_rewritten);
  the item stays open for planning and running a system view's query, and
  the other reads it lists.
