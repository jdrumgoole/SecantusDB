### Rust PG server: a composite type's relation has its own oid

`CREATE TYPE c AS (...)` now draws the relation's oid first and then the
type's, as PostgreSQL's `heap_create_with_catalog` does, so
`pg_type.typrelid` and `pg_type.oid` differ and `pg_class.reltype` names
the type.

#### Fixed

- A standalone composite type and its `pg_class` relation shared one oid,
  so `col_description` of the type's oid answered an attribute's comment.
  Fixes RP-1693 (tests/backlog/test_rp_found_rp1370.py::test_composite_relation_has_its_own_oid)
- A keyed `pg_attribute` read now meets its table's own row type by the
  relation's oid, and its check that the row type is a table's finds the
  table by name through the catalog version's index: it had built a set
  of every table's name on each read, which put the first catalog query
  after DDL 20% over at 3,200 tables against RP-1073's bound of a tenth
  (`tests/backlog/test_rp_catalog_latency.py::test_the_first_catalog_query_after_ddl_costs_the_same_at_3200_tables_within_a_tenth`).
