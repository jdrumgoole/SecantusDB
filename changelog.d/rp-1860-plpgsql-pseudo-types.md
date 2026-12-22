### A PL/pgSQL function refuses a pseudo-type argument or result

The Rust PostgreSQL server now runs `plpgsql_validator`'s type checks on
CREATE FUNCTION / PROCEDURE ... LANGUAGE plpgsql, as PostgreSQL 15 does.

#### Fixed

- A PL/pgSQL routine taking a pseudo-type (`cstring`, `"any"`, `internal`,
  `void`, `trigger`, `record[]`, a shell type, ...) other than a
  polymorphic one or `record` is refused with 0A000 `PL/pgSQL functions
  cannot accept type ...`; a result that is a pseudo-type other than
  `trigger`, `event_trigger`, `record`, `void` or a polymorphic one with
  `... cannot return type ...`. The result is checked first, and covers a
  single OUT column and RETURNS TABLE.

Fixes RP-1860 (tests/backlog/test_rp_found_rp1220.py::test_plpgsql_function_refuses_a_pseudo_type)
