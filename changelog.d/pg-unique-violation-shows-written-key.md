### A PostgreSQL unique violation shows the key as it was written

When the Rust PostgreSQL server refused a duplicate key, the error's DETAIL
was built from the storage index's key, not from the row the statement tried
to write. An unsized `bpchar` is compared with its trailing blanks ignored,
so inserting `'k  '` beside `'k'` reported `Key (a)=(k) already exists.`
where PostgreSQL 15.20 reports `Key (a)=(k  )`. Every write path now shows
the refused row's own value: INSERT, UPDATE, ON CONFLICT, MERGE and COPY. A
composite PRIMARY KEY's `bpchar` members are still shown trimmed, because
they are stored that way (RP-1341).

An `EXCLUDE` constraint whose operators are all `=` now reads the existing
key from the row that holds it. Equal keys need not print alike: a `numeric`
`1.00` conflicts with an existing `1.0`.

Checking each path against PostgreSQL also found that `CREATE TABLE (LIKE)`
and `PARTITION OF` turned an unsized `bpchar` column into `char(1)`. The new
table then refused longer values, and a COPY into the partition dropped a
value's trailing blanks. A table created that way before this change keeps
its `char(1)` column.

#### Fixed

- `secantus-pg`: a unique violation's DETAIL shows the attempted row's key,
  and an all-`=` exclusion violation's shows the existing row's own key.
  Fixes RP-1340
  (tests/backlog/test_rp_found_rp693.py::test_a_unique_violation_shows_the_new_value_as_written,
  tests/backlog/test_rp_found_rp1340.py::test_a_unique_violation_shows_the_attempted_key,
  tests/backlog/test_rp_found_rp1340.py::test_a_copy_violation_shows_the_attempted_key,
  tests/backlog/test_rp_found_rp1340.py::test_an_exclusion_shows_both_keys_as_written).
- `secantus-pgplan`: `CREATE TABLE (LIKE)` and `PARTITION OF` keep an unsized
  `bpchar` column, or an array of them, unsized, and its default whole.
  Fixes RP-1561
  (tests/backlog/test_rp_found_rp1340.py::test_a_copied_unsized_bpchar_stays_unsized).
- `secantus-pg`: a violated key's `char(n)` is padded to its width, a NULL in
  an expression index's key is `null`, and a `bytea`, `interval` or
  `timestamp` is its text rather than its stored form. Fixes RP-1562
  (tests/backlog/test_rp_found_rp1340.py::test_a_violated_key_is_shown_as_its_text).
- `secantus-pg`: outside `public`, a unique violation's constraint field is
  the constraint's bare name, and its schema field is right over an
  expression index too. Fixes RP-1564
  (tests/backlog/test_rp_found_rp1340.py::test_a_violation_names_its_schema_and_constraint_apart).
