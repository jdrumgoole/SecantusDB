### A time-series meta sort after a `$match` on measurements counts its scan

A time-series aggregate that filters measurements and then sorts on the
meta field now reports what mongod 8.2.11 does: a collection scan of every
bucket and an in-memory sort (`docsExamined` 300, `hasSortStage`), where
this server's profile and slow-query lines counted nothing.

#### Fixed

- Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_time_series_group_reads_as_many_buckets_as_mongod)
