### A view column of a domain is of the domain in `pg_attribute`

The Rust PostgreSQL server recorded a view column of a domain as the
domain's base type: `create view v as select dd from u`, with `dd` of a
domain, listed `integer` in `pg_attribute` where PostgreSQL lists the
domain. A view column now keeps its domain, as `DefineView` records it.

#### Fixed

- A view column of a domain, of a domain over an array, of an element of
  an array of a domain (`ad[1]`, `(array[dd, dd])[1]`) or of an inner
  view's domain column is of the domain in `pg_attribute` and in the
  view's row type. A view column of an array of a domain no longer names
  its row-type field by oid.

Fixes RP-1623 (tests/backlog/test_rp_found_rp1353.py::test_view_column_of_a_scalar_domain,
tests/backlog/test_rp_found_rp1353.py::test_view_columns_of_domain_elements_and_inner_views)
