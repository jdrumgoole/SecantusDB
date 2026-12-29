### The Rust PG server treats a char(n) column met with text as PostgreSQL does

A `char(n)` column compared with a `text` or `name` value is, in PostgreSQL, a
cast of the column (`rtrim1`): an expression with no statistics. The Rust
PostgreSQL server now plans it that way, and prices comparisons of an
expression with an array or an IN list, which it left unpriced.

#### Fixed

- `c >= 'x'::text` over a `char(n)` column is estimated as an expression with
  no statistics, its cast's call charged, and printed after a cheaper qual, as
  on PostgreSQL 15.20, where it was estimated from the column's statistics; a
  BETWEEN with one `text` bound keeps the other bound the column's, and a
  `name` constant meets the column through `text`'s operators. Fixes RP-1586
  (`tests/backlog/test_rp_found_rp1313.py::test_a_text_constant_has_no_statistics`,
  `test_a_char_column_met_with_text_is_an_expression`).
- `expr = ANY (array)`, `expr <> ALL (array)` and `expr IN (...)` over an
  expression are priced (`scalararraysel`) where they were unpriced
  (`test_an_array_comparison_of_an_expression_is_priced`).
- An equality of two columns of one table under different collations prints
  its relabelled member, `(t)::text = n`, as a join's did
  (`test_a_columns_equality_under_two_collations_is_relabelled`).
