### A hinted time-series read, and a `$group` of measurements, count what they examined

A time-series read under a hint to an index now scans that index within the
bounds its filter gives, and one under `{$natural: 1}` reads every bucket
and no key, as mongod 8.2.11's do: both had read all of the default index.
A `$group` over the measurements with no `$match` reads the buckets through
its cursor, and its slow-query line counts them.

#### Fixed

- `keysExamined` and `docsExamined` for a hinted time-series read, for
  `{$natural: 1}` under a collation too.
- A scan of an index over the buckets counts no key past one run of keys,
  nor between the points mongod's slot-based engine seeks one by one, and
  does not fetch a bucket its own filter leaves out, hinted or not.
- `keysExamined` and `docsExamined` for a time-series `$group` over the
  measurements.
  Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_hinted_time_series_read_counts_what_it_examined, tests/backlog/test_rm_355_364.py::test_a_hinted_time_series_group_counts_what_sbe_examined, tests/backlog/test_rm_355_364.py::test_a_natural_hint_under_a_collation_counts_what_it_examined, tests/backlog/test_rm_355_364.py::test_a_time_series_group_of_measurements_counts_what_it_examined)
