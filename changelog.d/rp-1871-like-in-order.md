### CREATE TABLE resolves its elements in order

A column of a shell type written before a `LIKE` clause is now refused
first, as PostgreSQL's `transformCreateStmt` transforms the table
elements in order.

#### Fixed

- `create table t (x s.sh, like nosuch)` answered 42P01 for `nosuch`;
  it now answers PostgreSQL's 42704 `type "s.sh" is only a shell`.

Fixes RP-1871 (tests/backlog/test_rp_found_rp1380.py::test_like_expanded_in_place)
