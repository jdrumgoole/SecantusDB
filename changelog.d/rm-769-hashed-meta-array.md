### A hashed index on a time-series metaField refuses an array meta

A time-series collection with a hashed index on its `metaField` now builds
that index over its buckets as `meta`, as mongod 8.2 does, so a measurement
whose meta is an array is refused with write error 16766 ("hashed indexes do
not currently support array values. Found array at path: meta") and nothing
is stored.

#### Fixed

- Fixes RM-769 (tests/backlog/test_rm_found_rm732.py::test_a_hashed_meta_index_refuses_an_array_meta_field)
