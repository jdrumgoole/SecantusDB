### Rust PG server: `pg_get_viewdef` prints `= ANY (subquery)` as `IN`

`get_sublink_expr` represents an `= ANY` sublink as `IN` however the query
spelled it, so `create view v as select k from p where k = any (select k
from p)` reads back as `WHERE (p.k IN ( SELECT ...))` on PostgreSQL 15.20.
The printer wrote `IN` only when the query had written `IN`, and `= ANY (`
otherwise.

#### Fixed

- `pg_get_viewdef` prints an `= ANY` sublink as `IN`, in
  both print modes; other operators keep `op ANY (...)`.

Fixes RP-1225 (tests/backlog/test_rp_found_rp1095.py::test_pg_get_viewdef_prints_an_equals_any_sublink_as_in)
