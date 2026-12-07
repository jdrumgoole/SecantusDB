### A time-series aggregate sorted on the meta field counts its buckets as mongod does

The Rust MongoDB server reads a time-series `aggregate` that begins with a
`$sort` on the meta field alone through the buckets' plan, as mongod 8.2
does, and its slow-query line and profile entry now report what that plan
examined: one key and one bucket for each bucket the default index reaches
(300 of 300, 50 under `{m: {$lt: 50}}`, 5 under a `$limit: 5`), and no
`hasSortStage`, since the index gives the order.

#### Fixed

- The line of a time-series `aggregate` sorted on its meta field carried no
  `keysExamined` / `docsExamined` and reported an in-memory sort that
  mongod does not make. Fixes RM-363 in part
  (tests/backlog/test_rm_355_364.py::test_a_time_series_group_reads_as_many_buckets_as_mongod).
