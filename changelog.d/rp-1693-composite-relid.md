### Rust PG server: a composite type's relation has its own oid

`CREATE TYPE c AS (...)` now draws the relation's oid first and then the
type's, as PostgreSQL's `heap_create_with_catalog` does, so
`pg_type.typrelid` and `pg_type.oid` differ and `pg_class.reltype` names
the type.

#### Fixed

- A standalone composite type and its `pg_class` relation shared one oid,
  so `col_description` of the type's oid answered an attribute's comment.
  Fixes RP-1693 (tests/backlog/test_rp_found_rp1370.py::test_composite_relation_has_its_own_oid)
