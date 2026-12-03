### Rust PG server: a malformed array literal says what is wrong, as `array_in` does

The Rust PostgreSQL server's array input is now a port of PostgreSQL
15.20's `array_in` (`arrayfuncs.c`): the dimension decoration, the
`ArrayCount` state machine over the braces, then `ReadArrayStr` reading
each element. A malformed literal was already refused with the right
22P02 and message, but without the DETAIL PostgreSQL gives, and a few
literals got a different answer altogether.

#### Fixed

- `malformed array literal` carries PostgreSQL's DETAIL: `Array value
  must start with "{" or dimension information.`, `Unexpected ","
  character.`, `Unexpected end of input.`, `Junk after closing right
  brace.`, `Multidimensional arrays must have sub-arrays with matching
  dimensions.`, `Specified array dimensions do not match array
  contents.`, `Missing "=" after array dimensions.` and the rest. An
  error found inside the braces quotes the literal from its first brace
  (`'[1:2]=  {1,}'` reports `"{1,}"`), as PostgreSQL's does. Fixes
  RP-1428 (`tests/backlog/test_rp_nonnullable.py::test_malformed_array_literal_detail`).
- An array literal nested more than six deep (`'{{{{{{{1}}}}}}}'::int[]`)
  or decorated with seven dimensions is refused with 54000 `number of
  array dimensions (7) exceeds the maximum allowed (6)`. The first was
  accepted, the second a 22P02. Fixes RP-1822
  (`tests/backlog/test_rp_found_rp1428.py::test_an_array_literal_past_six_dimensions`).
- A dimension bound is read as C's `atoi` reads it: `'[1-2]={1}'` is
  `{1}`, and `'[99999999999:99999999999]={1}'` is
  `[1215752191:1215752191]={1}`. Both were refused. Fixes RP-1823
  (`tests/backlog/test_rp_found_rp1428.py::test_a_dimension_bound_is_read_as_atoi_reads_it`).
- `'{{1},{{2}}}'::int[]`, whose sub-arrays nest unevenly, is
  `{{{1}},{{2}}}`: each element is placed by its brace indexes in the
  dimensions `ArrayCount` found. It was a ragged value no PostgreSQL
  array can be. Fixes RP-1824
  (`tests/backlog/test_rp_found_rp1428.py::test_uneven_nesting_places_elements_as_read_array_str_does`).
