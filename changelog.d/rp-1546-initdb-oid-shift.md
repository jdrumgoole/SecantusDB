### Rust PG server: a new store numbers its built-in objects as initdb does on its host

PostgreSQL's `initdb` hands out oids in creation order: after `ucs_basic`
it imports the host's libc locales, then the collations of the ICU library
it links, and only then makes the snowball dictionaries,
`information_schema` and `plpgsql`. So on PostgreSQL every one of those
oids depends on the machine the cluster was created on. A new
`secantusd-pg` store now does the same: it reads the host's ICU (opened at
run time, so the server does not need ICU to start) as
`pg_import_system_collations` does, persists the list with the store, and
numbers everything after it accordingly. On Ubuntu 24.04 with ICU 74 that
puts `und-x-icu` at 12344 and `information_schema` at 13255, as PostgreSQL
15.20 does there, where the server used to answer the macOS reference
cluster's 12713 and 13679 everywhere.

#### Changed

- The built-in ICU collations are the host ICU's own: its locales, its
  `collversion`s and its English display names as comments, read once
  when the store is created and never again. A host without an ICU
  library gets the recorded reference list, says so in the server's log
  and records it with the store. Strings are still ordered by ICU4X; a
  collation only the host's ICU has is refused by name (0A000) when ICU4X
  cannot build its locale, or would tailor it where the host's ICU does
  not (or the other way round).
- The store's collations and numbering are recorded as one document, so
  a store is numbered entirely or not at all: a creation interrupted
  before it is started over on the next open, and a record whose oids
  differ from what its numbering gives is refused by name, never
  renumbered. `locale -a` that cannot be run fails the store's creation,
  as it fails `initdb`.
- `CREATE EXTENSION` gives the extension the OID counter's next oid,
  before its types, as PostgreSQL does; it was a number inside `initdb`'s
  band (13827, `information_schema.routine_privileges`' row type's).
  Extensions an older server created keep theirs.
- Every recorded catalog oid from 12341 up (rows, `pg_class`,
  `pg_attribute`, `pg_type`, `pg_depend`, the text-search catalogs, the
  system views, the catalog index and statistics models, the TOAST
  relations' names) and every such oid the server uses itself (`plpgsql`'s
  language, handlers and extension, the `information_schema` namespace and
  domains, the snowball template, `english`) moves with the host's
  collations. Imports past the reference's 372 no longer go to oids from
  15000; they take the oids after `ucs_basic`, as on PostgreSQL.
- A store an older server made keeps the reference numbering its objects
  may already refer to. `SECANTUS_PG_REFERENCE_INITDB=1` creates a store
  numbered as the reference cluster was, which the recorded corpus
  answers are run against.

#### Fixed

- `reltuples` of `pg_collation`'s and `pg_description`'s indexes is the
  number of rows the server makes, as their tables' already was.
- Fixes most of RP-1546
  (`tests/backlog/test_rp_catalog_reads.py::test_the_icu_collations_follow_the_hosts_libc_imports`,
  `tests/backlog/test_rp_catalog_reads.py::test_every_later_initdb_object_follows_the_hosts_collations`,
  `tests/test_rust_pgserver_slice.py::test_a_reference_numbered_store_has_the_reference_clusters_initdb_oids`,
  `tests/test_rust_pgserver_slice.py::test_an_extension_takes_the_next_oid_before_its_types`).

#### Still open

- RP-1546: `pg_collation`'s and `pg_description`'s heap and index page
  models, and `initdb`'s statistics of them, are still the reference
  cluster's (`tests/backlog/test_rp_catalog_reads.py::test_the_host_dependent_catalogs_pages_and_statistics`).
- Collations order as ICU4X and the reference's ICU do, not as the
  host's ICU version does: on Ubuntu 24.04's ICU 74 the Devanagari
  conjunct order of `kok`, `kok-IN` and `mr` differs (RP-1546).
