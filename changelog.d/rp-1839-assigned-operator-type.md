### An UPDATE or INSERT of a mistyped operator expression is refused

The Rust PostgreSQL server now types an assigned comparison or `||`
expression as parse analysis does, and refuses it before any row is read.

#### Fixed

- `update pt set a = 1 > 0` and `insert into pt (a) values (1 > 0)` over an
  `integer` column wrote 0 / 1; they are now 42804 ("column "a" is of type
  integer but expression is of type boolean") at the expression, as on
  PostgreSQL 15. `set a = t || 'x'` and `set (a, b) = (1, t || 'x')` are
  42804 for type `text` instead of a 22P02 per row (or nothing over an
  empty table).

Fixes RP-1839 (tests/backlog/test_rp_found_rp1293.py::test_an_assignment_of_a_mistyped_expression_is_refused)
