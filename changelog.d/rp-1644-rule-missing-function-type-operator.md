### A rule action's missing function, type or operator is refused

`CREATE RULE` with an action that calls a function, casts to a type or uses
an operator that does not exist now fails with PostgreSQL's error at the
name, instead of storing the rule.

#### Fixed

- A rule action's missing function is 42883 `function nosuchfn(integer)
  does not exist`, with PostgreSQL's signature (named arguments as
  `name => type`) and HINT; an ambiguous one is 42725. A missing type is
  42704 `type "..." does not exist`, a missing operator 42883 `operator
  does not exist: integer === integer` (42725 when not unique), and a
  missing schema in a function or type name 3F000, each at its position.
- `pg_operator.oprcode` of a user operator is its function's `regproc`, so
  `oprcode::oid` gives the function's oid, as on PostgreSQL. It held the
  name, the cast failed, and any user operator in the database switched off
  the rule and view analysis.
- `pg_proc.pronargdefaults` of a user function counts its defaulted
  parameters. It was 0, so a rule calling a function without its defaulted
  arguments found no function.

Fixes RP-1644 (tests/backlog/test_rp_found_rp1361.py::test_rule_action_missing_function_type_operator,
tests/backlog/test_rp_found_rp1361.py::test_rule_action_with_user_objects,
tests/backlog/test_rp_found_rp1361.py::test_user_operator_and_function_catalog_rows)
