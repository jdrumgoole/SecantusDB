### An `$unwind` or `$redact` after a classic `$group` counts mongod's interrupt checks

The `Slow query` line of an aggregate that groups classic after
`$addFields`-like stages, then runs an `$unwind` or a `$redact`, now prints
mongod 8.2.11's `numInterruptChecks`, its `getMore`s included. What each
stage passes on is now kept by the pipeline's one run. Counting it used to
split the pipeline after the `$group`, and run part of it again, which
miscounted the sorts after it.

#### Fixed

- `numInterruptChecks` for `[{$addFields}, {$group}, {$unwind}]` and
  `[{$addFields}, {$group}, {$redact}]`, with `$skip`s, `$limit`s and a
  `$sort` before them, where the line printed none. Part of RM-360
  (tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks).
- `numInterruptChecks` for a `$match` after a `$sort` and `$limit` after
  such a `$group`: it went on past the documents the `$sort` kept (17 to
  mongod's 15).
- `metrics.query.sort` for a `$sort` after such a `$group`: its bytes were
  sized as documents read from disk, and a `$match` after a `$skip` counted
  the `$sort` three times
  (tests/mongod_live/test_interrupt_checks.py::test_a_sort_after_a_group_is_counted_once).
