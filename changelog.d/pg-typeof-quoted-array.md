### `pg_typeof` of an array of a user type prints it as PostgreSQL does

`pg_typeof(null::"S"."Arr"[])` now answers `"S"."Arr"[]` on `secantusd-pg`,
each part of the name quoted and qualified as `format_type` prints it,
where it answered the bare internal key `S.Arr[]`.

#### Fixed

- `pg_typeof` numbered a user enum, domain or range but not its array
  type, so an array's name fell back to text and lost its quoting. It
  now returns the array's `regtype`, which renders the element as
  visible on the search path (`"Arr"[]` with `"S"` on it) and compares
  equal to `'"S"."Arr"[]'::regtype`.
- Fixes RP-1470 (`tests/backlog/test_rp_found_rp1233.py::test_pg_typeof_quotes_an_array_element`).
