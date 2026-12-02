### Rust MongoDB server: a time-series read follows a `$natural` hint's direction

A `{$natural: -1}` hint or sort on a time-series collection now reads its
buckets last to first, as `mongod` 8.2.11 does. Each bucket's measurements
keep their own order.

#### Fixed

- `find` and `aggregate` read a time-series collection backward under
  `{$natural: -1}`, streamed bucket by bucket where the forward read is, so
  the read counts the buckets it examined.
  Fixes RM-918 (tests/backlog/test_rm_found_2026_11_30_rm363.py::test_a_natural_hint_on_a_time_series_collection_gives_its_direction,
  tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_backward_time_series_read).
- A `$natural` hint's direction is a number equal to 1 or -1: 1.5 was taken
  as 1. `aggregate`, its `explain` and `update` now check it too, on any
  collection, and a `distinct` of a collection that does not exist no longer
  does.
  Fixes RM-1046 (tests/backlog/test_rm_found_2026_12_01_rm918.py::test_every_command_checks_a_natural_hints_direction).
- A hinted `$geoNear` of a collection that does not exist says so (26).
  Fixes RM-1047 (tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_hinted_geo_near_of_a_missing_collection).
