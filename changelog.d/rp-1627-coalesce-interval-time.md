### Rust PG server: `COALESCE` of an interval and a time is refused

`time` and `timetz` are category D in PostgreSQL, as the timestamps are, so
`select_common_type` refuses to mix them with an interval (category T).

#### Fixed

- `coalesce('1 day'::interval, '10:00'::time)` (and CASE / GREATEST /
  LEAST over the same parts) is 42804 `COALESCE types interval and time
  without time zone cannot be matched`, as on PostgreSQL 15.20, where it
  answered the interval.

Fixes RP-1627 (tests/backlog/test_rp_found_rp1353.py::test_coalesce_of_an_interval_and_a_time)
