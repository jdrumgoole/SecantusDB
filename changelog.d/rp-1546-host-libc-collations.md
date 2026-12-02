### Rust PG server: a new store imports the host's libc collations, as initdb does

A fresh `secantusd-pg` store now runs PostgreSQL's
`pg_import_system_collations` against its host: each `locale -a` name of a
server encoding becomes a libc collation, followed by its
encoding-stripped alias, at the oids after `ucs_basic`. The list is
persisted when the store is created and never re-read, so a store keeps
its collations wherever it moves, as a cluster does.

#### Added

- libc collations from the host (`COLLATE "en_US"`), ordered through the
  host's `strxfrm_l`, with glibc's version in `pg_collation.collversion`,
  a column the catalog lacked until now. `ucs_basic` is 12340, PostgreSQL
  15's oid; it was 962, PostgreSQL 16's. Partly fixes RP-1546
  (`tests/backlog/test_rp_catalog_reads.py::test_a_fresh_server_imports_the_hosts_libc_collations`).

#### Fixed

- `pg_class.reltuples` of `pg_collation` and `pg_description` is the
  number of rows the server makes, not a reference cluster's count
  (`tests/backlog/test_rp_catalog_reads.py::test_a_fresh_servers_collations_and_comments_are_the_recorded_ones`).
- Every built-in ICU collation's comment was on another collation
  (`und-x-icu` read "Danish (Denmark)"). The comments were recorded under
  another cluster's oids, so they are now kept by collation name. The
  same record put the snowball dictionaries' and configurations'
  comments on ICU collations too, and listed `plpgsql`'s extension
  comment twice. Fixes
  RP-1763
  (`tests/backlog/test_rp_catalog_reads.py::test_each_icu_collation_carries_its_own_comment`).

#### Still open

- RP-1546: the ICU collations, and every later initdb object, keep the
  reference cluster's oids. On PostgreSQL these move with the host's
  locale count.
