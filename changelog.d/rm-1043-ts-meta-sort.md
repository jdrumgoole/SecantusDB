### A time-series read sorted on its meta field sorts its buckets

The Rust MongoDB server now sorts a time-series collection's buckets on the
meta field, below the unpacking, as mongod 8.2.11 does, so each series'
measurements keep their bucket's order under `sort: {m: 1}`, a `$natural`
hint of either direction, and an aggregate's leading `$sort` after `$match`es
on the meta field alone.

#### Fixed

- A `find` or `aggregate` of a time-series collection sorted on its meta
  field sorted the unpacked measurements and left those of one series in
  the sorter's tie order; it now sorts the buckets.
  Fixes RM-1043 (tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_meta_sort_of_a_time_series_collection_sorts_its_buckets, tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_meta_sort_orders_the_buckets_of_one_series)
