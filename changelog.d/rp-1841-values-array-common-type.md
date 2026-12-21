### VALUES and ARRAY refuse parts of two type categories in analysis

The Rust PostgreSQL server now chooses a VALUES column's and an ARRAY
constructor's common type as PostgreSQL's `select_common_type` does, while
the statement is analysed.

#### Fixed

- `values (1), (1 + 1.5), ('a' || 'b')` is 42804 "VALUES types numeric and
  text cannot be matched" at 25, and `select array[a, t || 'x'] from pt`
  42804 "ARRAY types integer and text cannot be matched" at 17, over any
  table, empty or not. Each was cast row by row (22P02, or no error at all
  over an empty table). The common-type check also reports the type it has
  promoted to, as PostgreSQL does (`numeric`, not the first row's
  `integer`), and `'a' || 'b'` is typed `text` (`unknown || unknown`
  resolves as `text || text`).

Fixes RP-1841 (tests/backlog/test_rp_found_rp1293.py::test_values_and_array_of_unmatched_types_are_refused)
