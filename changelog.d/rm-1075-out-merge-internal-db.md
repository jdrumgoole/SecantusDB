### `$out` and `$merge` refuse the internal databases

`$out` and `$merge` into `admin`, `local` or `config` are refused as mongod
8.2 refuses them, with 31321 "Can't $out to internal database: <db>" and
31320 "Cannot $merge to internal database: <db>", even when the pipeline
produces no document. They used to write there, so an `$out` could replace
`config.clusterParameters`.

#### Fixed

- Fixes RM-1075 (tests/backlog/test_rm_found_2026_12_01_rm418.py::test_out_and_merge_into_config_are_refused)
