### Rust PG server: a fresh server's `pg_class` holds `initdb`'s sizes for the shared catalogs and `pg_statistic`

`pg_class` takes each built-in relation's `relpages`, `reltuples` and
`relallvisible` from a literal that had been dumped from a database of a
shared PostgreSQL cluster, whose shared catalogs held that cluster's roles
and dependencies and whose `pg_statistic` held its databases' ANALYZEs. A
fresh server now shows what `initdb` leaves: `pg_shdepend` empty,
`pg_authid` 13 roles and `pg_auth_members` 3 rows on one all-visible
block, `pg_statistic` 404 rows on 19 all-visible blocks, and their indexes
sized to match. The planner sizes those catalogs from the same numbers, and
a first database-wide ANALYZE no longer finds them changed.

#### Fixed

- `pg_class` of `pg_shdepend`, `pg_authid`, `pg_auth_members`,
  `pg_statistic` and their indexes on a fresh server.
  Fixes RP-1144 (tests/backlog/test_rp_catalog_reads.py::test_a_fresh_servers_pg_class_holds_a_fresh_clusters_sizes)
