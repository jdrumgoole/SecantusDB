### Rust PG server: CALL finds a procedure whose parameter is a domain

`call p(4)` for `p(x d)`, `d` a domain over `int`, runs as it does on
PostgreSQL 15.20, and a domain-typed OUT or INOUT column goes out as its
base type.

#### Fixed

- Overload resolution for a user routine sees through a domain parameter to
  its base type (`find_coercion_pathway`), so CALL found no procedure of a
  domain parameter (42883). Among several candidates a domain parameter has
  its base type's category and is never preferred, and a domain argument is
  taken as its base (`func_select_candidate`): `call o('4')` over `o(d)`
  and `o(int8)` is 42725, where it was 0A000.
- A CALL's output column of a domain type went out as `text`; it is the
  domain's base type (or a user type's own oid), as `printtup.c` sends it.
- Fixes RP-1472 (`tests/backlog/test_rp_found_rp1233.py::test_call_finds_a_domain_parameter`,
  `test_call_narrows_a_domain_parameter_by_its_base`).
