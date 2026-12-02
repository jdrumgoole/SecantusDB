### A `$geoNear` on a time-series collection must name its `key`

The Rust MongoDB server now refuses a `$geoNear` with no `key` over a
time-series collection as mongod 8.2 does, with 5892921, instead of
answering that it found no geo index (27).

#### Fixed

- Fixes RM-1045 (tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_geo_near_of_a_time_series_collection_needs_its_key)
