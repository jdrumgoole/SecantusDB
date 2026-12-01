### `serverStatus` gives `opLatencies` histograms

`serverStatus` with `opLatencies: {histograms: true}` answers a `histogram`
under each of `reads`, `writes`, `commands` and `transactions`, in mongod
8.2.11's 51 buckets. With `slowBuckets` the buckets at or above `slowms` are
merged into one, as mongod merges them. FTDC's sample has them when
`diagnosticDataCollectionEnableLatencyHistograms` is on.

#### Fixed

- `opLatencies` kept only totals, and ignored `histograms` and `slowBuckets`.
- A `serverStatus` section asked for as `null` was kept; mongod leaves it out.
- Each `opLatencies` entry lacked `queryableEncryptionLatencyMicros`.
- A `dbHash` was counted in `opLatencies.commands`; mongod counts it in `reads`.

Fixes RM-895 (tests/backlog/test_rm_219_diag_query_settings.py::test_server_status_latency_histograms, tests/backlog/test_rm_219_diag_query_settings.py::test_what_asks_for_latency_histograms, tests/backlog/test_rm_219_diag_query_settings.py::test_slow_buckets_are_merged_from_slowms).
Fixes RM-1027 (tests/backlog/test_rm_219_diag_query_settings.py::test_a_null_server_status_section_is_left_out).
Fixes RM-1028 (tests/backlog/test_rm_219_diag_query_settings.py::test_op_latencies_names_queryable_encryption).
Fixes RM-1032 (tests/backlog/test_rm_219_diag_query_settings.py::test_a_db_hash_is_timed_as_a_read).
