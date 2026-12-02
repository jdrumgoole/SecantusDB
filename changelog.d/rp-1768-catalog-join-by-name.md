### A catalog join by a relation's name no longer reads every relation

A join of `pg_attribute` to `pg_class` by a relation's name -- the shape
`psql`'s `\d` family and ORM introspection send -- read every relation's
attributes, so it slowed as the schema grew: a debug build took 21 ms
with no other table and 94 ms with 400, and a release build 484 ms at
3,200 (PostgreSQL 15.20: 0.3 to 0.4 ms). It now costs the same however
many tables there are, as PostgreSQL's nested loop over
`pg_class_relname_nsp_index` and `pg_attribute_relid_attnum_index` does.

#### Fixed

- A join of a system catalog keyed by its oid index (`pg_attribute`,
  `pg_class`, `pg_type`) reads that catalog only for the one key its other
  side's rows hold, in the materialised, streamed and narrow join paths,
  wherever the catalog's unmatched rows are dropped.
- A read of `pg_class` by `relname` builds only that name's rows, as its
  `pg_class_relname_nsp_index` returns them.
- A prepared statement's Execute, outside a transaction block, reads the
  shared committed table definitions rather than decoding the whole
  catalog several times over.
- The catalog page model counts a nested loop's inner index scan once
  per outer `pg_class` row, keyed by its oid, rather than as a scan of the
  whole index.
- Join costing finds one table's definition without copying every one,
  and `pg_collation`'s ICU versions are looked up by name rather than by
  scanning the table for each collation.

Fixes RP-1768 (`tests/backlog/test_rp_catalog_latency.py::test_a_catalog_join_by_relation_name_costs_the_same_at_400_tables`);
new regression tests `tests/test_rust_pg_catalog_joins.py`, twelve join
shapes against PostgreSQL 15.20's answers, unprepared and prepared.
