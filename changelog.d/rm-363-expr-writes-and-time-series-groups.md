### A contested `$expr` write runs as its trial, and a time-series `$group` counts its buckets

A write whose filter holds an `$expr`, and whose plan is chosen by trial,
now gives that trial the command's variables. It counts what it examined,
and it changes the document mongod 8.2.11 changes: an update of one over an
`$or` with a `let` variable could change another. A time-series `$group`
beside other stages reads its buckets as mongod does, and one that only
lists the meta field's values reads the default index's keys alone.

#### Fixed

- `keysExamined` and `docsExamined` for an unsorted contested write with an
  `$expr`, and the document a write of one takes.
- `keysExamined` and `docsExamined` for a time-series `$group` after a
  `$set`, `$project`, `$limit`, `$skip` or most `$sort`s, or before another
  `$group`; a `$limit` before it ends the read.
- A time-series `$group` with no accumulator on the meta field is a
  DISTINCT_SCAN of the default index, which fetches no bucket.
  Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_contested_expr_write_counts_what_it_examined, tests/backlog/test_rm_355_364.py::test_a_contested_expr_write_of_one_takes_the_same_document, tests/backlog/test_rm_355_364.py::test_a_time_series_group_beside_other_stages_counts_what_it_examined, tests/backlog/test_rm_355_364.py::test_a_time_series_group_reads_as_many_buckets_as_mongod)
- A time-series `$limit` reads no more buckets than it passes measurements,
  where nothing before it can drop one: 7 for `{$limit: 7}`, not 32.
  Fixes RM-934 (tests/backlog/test_rm_355_364.py::test_a_time_series_limit_reads_no_more_buckets_than_it)
- A `$group` by a document (`{x: "$m"}`) that a covered DISTINCT_SCAN
  answers gives `{x: null}` for a missing field, not `{}`.
  Fixes RM-935 (tests/backlog/test_rm_found_2026_11_30_rm363.py::test_a_covered_distinct_scan_groups_a_missing_field_as_null)
