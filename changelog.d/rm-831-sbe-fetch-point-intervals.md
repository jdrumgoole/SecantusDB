### `count` over an index scan of several points explains as mongod's SBE plan

`count` on a view (or a `$count` / field-less `$group`) whose filter a
`FETCH` over an index scan of several point intervals finishes, such as
`{b: {$in: [1, 2]}}`, now runs as mongod 8.2.11 does in SBE: an `unwind` of
the environment's array of seek keys feeding the `ixseek`, under the
`limit 1` `seek` of each document. The slot program and its execution
statistics come from running it.

#### Fixed

- The Rust MongoDB server explained such a count with the classic cursor.
  Fixes RM-831 (tests/backlog/test_rm_057_084.py::test_explain_of_count_on_a_view_fetching_from_index_intervals)
