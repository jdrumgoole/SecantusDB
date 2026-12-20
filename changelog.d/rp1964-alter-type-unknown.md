### ALTER COLUMN TYPE to an unknown type says the type does not exist

`alter table t alter column x type nosuchtype` answered 42804 `column "x"
cannot be cast automatically`; it now looks the type up first, as
PostgreSQL's `ATPrepAlterColumnType` does, and answers 42704 `type
"nosuchtype" does not exist`.

#### Fixed

- Fixes RP-1964 (tests/backlog/test_rp_found_rp1449.py::test_alter_column_type_to_an_unknown_type_is_42704)
