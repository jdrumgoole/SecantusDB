### Rust PG server: operators and aggregates find a type on the search path

CREATE / DROP OPERATOR and CREATE / DROP AGGREGATE now look their operand,
argument and state types up through `search_path`, as PostgreSQL does.

#### Fixed

- With an enum `e` of schema `s` on the path, `create operator ### (leftarg
  = e, rightarg = e, function = eq)`, `create aggregate ag(e) (...)`, and
  their DROPs were 42883; they now succeed. DROP OPERATOR / AGGREGATE IF
  EXISTS over a `public` type the path does not reach now notices `type "h"
  does not exist, skipping`.

Fixes RP-1927 (tests/backlog/test_rp_found_rp1396.py::test_path_type_in_operator_and_aggregate)
