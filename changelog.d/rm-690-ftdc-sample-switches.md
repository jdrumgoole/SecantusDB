### The FTDC switches that add to the sample are parameters

`diagnosticDataCollectionEnableLatencyHistograms` and
`diagnosticDataCollectionVerboseTCMalloc` are registered, off by default and
settable at runtime, as on mongod 8.2.11; with the first on, FTDC's
`serverStatus` request asks for `opLatencies` histograms with slow buckets.

#### Fixed

- `getParameter` / `setParameter` of either switch answered 72.

Fixes RM-690, in part (tests/backlog/test_rm_219_diag_query_settings.py::test_the_sample_switches_are_parameters); files RM-895, `serverStatus` latency histograms.
