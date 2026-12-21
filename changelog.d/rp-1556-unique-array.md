### Rust PG server: a UNIQUE over an array compares the whole array

A UNIQUE constraint, unique index or all-`=` EXCLUDE over an array column
refused a row that only shared an element with a stored one: with `{1,2}`
stored, `{1,3}` was 23505. The storage index over an array is multikey, one
key per element, where PostgreSQL's `array_eq` compares the whole value.

#### Fixed

- An array column's UNIQUE is keyed by the whole array, wrapped in its
  hidden key field, so only an equal array collides; its DETAIL shows the
  whole array.

Fixes RP-1556 (tests/backlog/test_rp_found_rp1340.py::test_a_unique_array_compares_the_whole_value)
