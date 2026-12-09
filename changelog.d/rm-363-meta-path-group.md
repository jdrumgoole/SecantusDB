### A time-series `$group` on a path in the meta field counts its bucket scan

The Rust MongoDB server's slow-query line and profile entry for a
`$group` with no accumulator on a path inside a time-series collection's
meta field (`{_id: "$m.x"}`) now carry the 300-of-300 bucket COLLSCAN
mongod 8.2.11 reports, instead of no counts at all.

#### Fixed

Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_time_series_group_reads_as_many_buckets_as_mongod)
