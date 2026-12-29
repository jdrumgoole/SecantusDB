### A WITH RECURSIVE item can read one written after it

The Rust PostgreSQL server runs the items of a `WITH RECURSIVE` in the
order PostgreSQL analyses them (`makeDependencyGraph`), each after the
items it reads, instead of in the order they are written.

#### Fixed

- `with recursive a1 as (select * from a2), a2 as (select 1 as q) select q
  from a1` returns its row instead of 42P01 `relation "a2" does not exist`.

Fixes RP-1646 (tests/backlog/test_rp_found_rp1361.py::test_with_recursive_forward_reference)
