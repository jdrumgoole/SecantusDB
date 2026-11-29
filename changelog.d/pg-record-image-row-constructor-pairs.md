### A row constructor compares by `record_image` operators over its composite fields

The Rust PostgreSQL server refused a comparison such as `row(v) *< row(w)`
with `operator does not exist: ca *< ca` when the fields were composite
values, and with `unknown *< unknown` when they were whole-row references.
PostgreSQL resolves each pair's operator in turn, and a composite field
coerces to `record`, so each pair is `record *< record`. The server now
resolves the pairs the same way and evaluates the comparison as
PostgreSQL builds it: `*=` ANDs the pairs, `*<>` ORs them, and an ordering
operator walks the pairs until one is unequal, answering NULL at a pair
holding a NULL.

#### Fixed

- `secantus-pgplan`: a `record_image` operator (`*=`, `*<>`, `*<`, `*<=`,
  `*>`, `*>=`) between two ROW constructors looks its operator up pair by
  pair (`make_row_comparison_op`). A pair of rows or untyped NULLs
  resolves to `record op record`; an untyped literal is then refused by
  `record_in` at the literal (0A000), and any other pair is 42883 naming
  that pair's types, `t.*` expanded to its columns first. `*=` and `*<>`
  over an anonymous row's `unknown` field compare its text, as
  `record_image_eq`'s `datum_image_eq` does, where the ordering operators
  stay `unexpected attlen: -2`.

Fixes RP-1174 (tests/backlog/test_rp_found_rp590.py::test_record_image_row_compare_over_a_composite_field)
