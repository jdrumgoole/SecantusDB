### Rust MongoDB server: `serverStatus` reports `metrics.queryExecutor`

`serverStatus().metrics` now has mongod's `queryExecutor` section, counting
the work reads and writes do: `scanned` (index keys examined),
`scannedObjects` (documents examined), `collectionScans` `{nonTailable,
total}` and `profiler.collectionScans`. A `find` and its `getMore`s count
one collection scan between them, a count of the whole collection
(`estimatedDocumentCount`) none, and an `explain` nothing, as on mongod
8.2.11.

#### Fixed

- Fixes RM-846 (tests/backlog/test_rm_found_2026_11_28_query_executor.py::test_a_find_moves_the_query_executor_counters_as_mongod)
