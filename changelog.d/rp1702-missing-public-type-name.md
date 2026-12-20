### A missing `public.` type is named as written by ALTER and COMMENT

`ALTER DOMAIN public.d ...`, `ALTER TYPE public.t OWNER TO ...` and
`COMMENT ON DOMAIN public.d` of a type that does not exist now report
42704 `type "public.d" does not exist` with no position, as PostgreSQL 15
does (`TypeNameToString`).

#### Fixed

- The qualifier was dropped from the message, and the COMMENT's error
  carried a position.

Fixes RP-1702 (tests/backlog/test_rp_found_rp1365.py::test_alter_of_a_missing_public_type)
