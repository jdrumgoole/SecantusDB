### Rust PG server: a recursive query's errors are positioned

A WITH RECURSIVE query's refusals now carry the error position PostgreSQL
gives them.

#### Fixed

- A recursive term that changes a column's type (42804) or collation
  (42P21) is positioned at the column, an aggregate in a recursive term
  (42P19) at the aggregate, and an item not of the recursive form at the
  item's name. The self-reference refusals ("must not appear more than
  once", "within a subquery", "within an outer join") are positioned at
  the reference, and an explicit collation conflict at the second
  `COLLATE`.

Fixes RP-1647 (tests/backlog/test_rp_found_rp1361.py::test_recursive_query_errors_positioned)
