### Rust MongoDB server: `$collStats` counts `latencyStats`, and `top` counts accesses

`$collStats`' `latencyStats` was always zeros. mongod keeps one record for
each collection, for `latencyStats` and `top` both, and adds to it at each
access an operation makes to the collection. This server now keeps the same
record; `top` had counted commands, each under the one collection it names.

#### Fixed

- `latencyStats` counts a collection's reads, writes and commands and the
  microseconds they took, and has mongod 8.2.11's `transactions` section,
  `queryableEncryptionLatencyMicros` and, with `histograms: true`, its
  histograms, with mongod's bucket bounds.
- `top` counts an `update` or `delete` once for each statement, what a
  `bulkWrite` and a `$merge` write, the collections of a `$lookup` or
  `$unionWith`, and a view with the collection beneath it. It no longer
  counts a command that did not parse, or a `validate`. An `aggregate` is
  timed until it starts to run, as mongod times it.
- Both start again when a collection is dropped, its database is dropped, it
  is renamed, or a rename, `$out` or `convertToCapped` replaces it; only
  `drop` did this for `top`.
- Fixes RM-924
  (tests/backlog/test_rm_040_split.py::test_latency_stats_count_operations,
  tests/backlog/test_rm_040_split.py::test_latency_stats_and_top_count_accesses,
  tests/backlog/test_rm_040_split.py::test_latency_stats_end_with_the_collection).

#### Known issues

- RM-961: a `$graphLookup`'s searches are not counted.
- RM-962: `top` lists the collections there are, not the ones it has counted.
